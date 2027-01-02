// Cargo-linked Rust host for the OGM-65 Cranelift/LLVM native GC proof.

#[path = "core_ir_lowering.rs"]
mod core_ir_lowering;
// This host consumes the OGM-66 call/construct plans; OGM-65 emitters in the shared
// module are exercised by the separate codegen/link driver, not by this binary.
#[allow(dead_code)]
#[path = "native_gc_codegen.rs"]
mod native_gc_codegen;

use anyhow::{Context as _, Result, ensure};
use core_ir_lowering::{LoweringDecision, NativeFunction, lower_function};
use native_gc_codegen::{
    NativeReentrantCallPlan, build_reentrant_call_codegen_plan,
    build_reentrant_construct_codegen_plan, build_reentrant_host_call_codegen_plan,
};
use ogma_compiler::compile_to_bytecode;
use ogma_core_ir::parse_and_verify;
use ogma_embedding::{
    ABI_MINOR, ABI_VERSION, COMPLETION_INTERRUPTED, COMPLETION_NORMAL, COMPLETION_THROW,
    EFFECT_MAY_ALLOCATE, EFFECT_MAY_GC, EFFECT_MAY_REENTER, EFFECT_MAY_THROW,
    EXECUTION_COMPLETION_INTERRUPTED, EXECUTION_INTERRUPTION_CANCELLED,
    EXECUTION_COMPLETION_RETURN, EXECUTION_COMPLETION_THROW, Engine, EngineConfig,
    ExecutionCompletion, ExecutionInterruption, ExecutionRequest, FEATURE_EXECUTION_CONSTRUCTS,
    FEATURE_NATIVE_EXECUTION_POLLS, FEATURE_PROPERTY_READS, FEATURE_PROPERTY_WRITES,
    HostCallCompletion, HostFunctionDescriptor, LoadedModuleId, MAX_C_PROPERTY_KEY_BYTES,
    NATIVE_ROOT_PROTOCOL_VERSION, NATIVE_SAFEPOINT_COLLECT, NativeF64FunctionDescriptor,
    OgmaCompletion, OgmaContextHandle, OgmaExecutionCompletionV1, OgmaHandle,
    OgmaHostFunctionDescriptor, OgmaNativeFrameDescriptorV1, OgmaNativeFrameHandle,
    OgmaNativeRootSlotV1, OgmaNativeSafepointMapV1, OgmaRuntime, OgmaStatus, SIGNATURE_GENERIC,
    SIGNATURE_ID_GENERIC, Value, ogma_abi_version, ogma_context_call, ogma_context_host_call,
    ogma_context_collect_unrooted, ogma_context_construct, ogma_context_create_number,
    ogma_context_create_object, ogma_context_get_number, ogma_context_get_property,
    ogma_context_release_value, ogma_context_set_property, ogma_native_frame_enter,
    ogma_native_frame_retain_root, ogma_native_frame_safepoint,
};
use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
use ogma_hybrid_artifacts::{
    FallbackPolicy, PrimaryExecutionPath, ProfileMode, sha256_hex, validate_manifest_path,
};
use ogma_interpreter::{CancellationToken, HostError};
use ogma_runtime::ValueType;
use oxc_allocator::Allocator;
use std::{
    ffi::c_void,
    fs,
    mem::size_of,
    path::Path,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const OGM65_NATIVE_GC_ENTRY_SYMBOL: &str = "ogma_ogm65_gc_probe";

const OGM66_TRANSITION_SOURCE: &str =
    include_str!("../sources/ogm66-native-transition-consumer.js");

const OGM66_HOST_CALL_SOURCE: &str =
    "function runOgm66NativeHostCall(bridge, value) { return bridge(value); }";

#[repr(C)]
#[derive(Clone, Copy)]
struct InlineSafepointV1 {
    struct_size: u32,
    safepoint_id: u32,
    live_slot_count: u32,
    reserved: u32,
    live_slots: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NativeGcMetadataV1 {
    magic: [u8; 8],
    struct_size: u32,
    protocol_version: u32,
    function_id: u64,
    root_slot_count: u32,
    safepoint_count: u32,
    maps: [InlineSafepointV1; 5],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NativeGcCfgMetadataV1 {
    magic: [u8; 8],
    struct_size: u32,
    protocol_version: u32,
    function_id: u64,
    root_slot_count: u32,
    safepoint_count: u32,
    maps: [InlineSafepointV1; 10],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NativeExecutionMetadataV1 {
    magic: [u8; 8],
    struct_size: u32,
    protocol_version: u32,
    function_id: u64,
    root_slot_count: u32,
    work_unit_version: u32,
    max_work_units_per_poll: u32,
    safepoints: [u32; 10],
    reserved: u32,
}

const _: () = {
    assert!(size_of::<NativeExecutionMetadataV1>() == 80);
    assert!(std::mem::offset_of!(NativeExecutionMetadataV1, reserved) == 76);
};

unsafe extern "C" {
    static ogma_ogm65_native_gc_metadata: NativeGcMetadataV1;
    static ogma_ogm65_cfg_gc_metadata: NativeGcCfgMetadataV1;
    static ogma_ogm67_native_execution_metadata: NativeExecutionMetadataV1;

    fn ogma_ogm67_native_loop_probe(
        runtime: *const c_void,
        context: *const OgmaContextHandle,
        descriptor: *const OgmaNativeFrameDescriptorV1,
        frame_out: *mut OgmaNativeFrameHandle,
        start: f64,
        limit: f64,
        step: f64,
        out_value: *mut f64,
        out_interruption: *mut u32,
        out_poll_count: *mut u64,
    ) -> OgmaStatus;

    fn ogma_ogm67_native_loop_baseline(
        start: f64,
        limit: f64,
        step: f64,
        out_value: *mut f64,
    ) -> OgmaStatus;

    fn ogma_ogm65_gc_probe(
        runtime: *const c_void,
        context: *const OgmaContextHandle,
        descriptor: *const OgmaNativeFrameDescriptorV1,
        roots: *mut OgmaNativeRootSlotV1,
        frame_out: *mut OgmaNativeFrameHandle,
        result_handle: *mut OgmaHandle,
    ) -> OgmaStatus;

    fn ogma_ogm65_property_probe(
        runtime: *const c_void,
        context: *const OgmaContextHandle,
        descriptor: *const OgmaNativeFrameDescriptorV1,
        roots: *mut OgmaNativeRootSlotV1,
        frame_out: *mut OgmaNativeFrameHandle,
        result_handle: *mut OgmaHandle,
    ) -> OgmaStatus;

    static ogma_ogm65_property_write_gc_metadata: NativeGcMetadataV1;

    fn ogma_ogm65_property_write_probe(
        runtime: *const c_void,
        context: *const OgmaContextHandle,
        descriptor: *const OgmaNativeFrameDescriptorV1,
        roots: *mut OgmaNativeRootSlotV1,
        frame_out: *mut OgmaNativeFrameHandle,
        result_handle: *mut OgmaHandle,
    ) -> OgmaStatus;

    fn ogma_ogm65_cfg_join_probe(
        runtime: *const c_void,
        context: *const OgmaContextHandle,
        descriptor: *const OgmaNativeFrameDescriptorV1,
        roots: *mut OgmaNativeRootSlotV1,
        frame_out: *mut OgmaNativeFrameHandle,
        result_handle: *mut OgmaHandle,
        left: f64,
        right: f64,
    ) -> OgmaStatus;
}

static FAIL_MODE: u8 = 1;
static PANIC_MODE: u8 = 2;
static CALLBACK_ERROR_MODE: u8 = 3;
static CFG_LEFT_MODE: u8 = 4;
static CFG_RIGHT_MODE: u8 = 5;
static PROPERTY_READ_MODE: u8 = 6;
static PROPERTY_WRITE_MODE: u8 = 7;
#[repr(C)]
struct NativeExecutionCallbackConfig {
    descriptor: *const OgmaNativeFrameDescriptorV1,
    measure_overhead: bool,
}

static NATIVE_EXECUTION_CALLBACK_STARTED: AtomicBool = AtomicBool::new(false);
static NATIVE_EXECUTION_LAST_POLL_COUNT: AtomicU64 = AtomicU64::new(0);

fn lower_native_gc_function() -> Result<NativeFunction> {
    let document =
        ogma_core_ir::parse_and_verify(include_str!("../fixtures/ogm65-native-gc-allocation.json"))
            .map_err(|diagnostics| {
                anyhow::anyhow!("verify OGM-65 Core IR fixture: {diagnostics:?}")
            })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!("OGM-65 Core IR fixture did not enter native lowering: {reasons:?}")
        }
    }
}

fn lower_native_gc_property_write_function() -> Result<NativeFunction> {
    let document = ogma_core_ir::parse_and_verify(include_str!(
        "../fixtures/ogm65-native-gc-property-write.json"
    ))
    .map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-52 named-property Core IR fixture: {diagnostics:?}")
    })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!(
                "OGM-52 named-property write fixture did not enter native lowering: {reasons:?}"
            )
        }
    }
}

fn lower_native_gc_property_function() -> Result<NativeFunction> {
    let document = ogma_core_ir::parse_and_verify(include_str!(
        "../fixtures/ogm65-native-gc-property-read.json"
    ))
    .map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-65 named-property Core IR fixture: {diagnostics:?}")
    })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!(
                "OGM-65 named-property fixture did not enter native lowering: {reasons:?}"
            )
        }
    }
}

fn lower_native_gc_join_function() -> Result<NativeFunction> {
    let document = ogma_core_ir::parse_and_verify(include_str!(
        "../fixtures/ogm65-native-gc-join-native.json"
    ))
    .map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-65 native CFG-join fixture: {diagnostics:?}")
    })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!("OGM-65 CFG-join fixture did not lower natively: {reasons:?}")
        }
    }
}

fn lower_native_execution_loop_function() -> Result<NativeFunction> {
    let document = ogma_core_ir::parse_and_verify(include_str!(
        "../../../tests/core-ir/fixtures/positive-loop-carried-values.json"
    ))
    .map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-67 canonical Number/F64 loop fixture: {diagnostics:?}")
    })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!("OGM-67 native loop fixture did not lower: {reasons:?}")
        }
    }
}

fn execution_safepoint_id(
    function: &NativeFunction,
    kind: &str,
    block_id: Option<&str>,
    instruction_id: Option<&str>,
    edge_target: Option<&str>,
) -> Result<u32> {
    let matches = function
        .gc_frame
        .safepoints
        .iter()
        .filter(|map| {
            format!("{:?}", map.kind) == kind
                && map.block_id.as_deref() == block_id
                && map.instruction_id.as_deref() == instruction_id
                && map.edge_target.as_deref() == edge_target
        })
        .collect::<Vec<_>>();
    ensure!(
        matches.len() == 1,
        "expected one OGM-67 {kind} map at block={block_id:?}, instruction={instruction_id:?}, edge={edge_target:?}"
    );
    ensure!(
        matches[0].live_values.is_empty() && matches[0].live_slots.is_empty(),
        "OGM-67 Number/F64 poll map unexpectedly contains GC roots: {:?}",
        matches[0].live_values
    );
    Ok(matches[0].id)
}

fn validate_linked_execution_metadata(
    function: &NativeFunction,
) -> Result<NativeExecutionMetadataV1> {
    // SAFETY: the generated object defines an immutable, aligned 80-byte record.
    let value = unsafe { ptr::read(ptr::addr_of!(ogma_ogm67_native_execution_metadata)) };
    ensure!(
        value.magic == *b"OGM67EX1",
        "linked OGM-67 metadata magic mismatch"
    );
    ensure!(
        value.struct_size as usize == size_of::<NativeExecutionMetadataV1>(),
        "OGM-67 metadata size mismatch"
    );
    ensure!(value.protocol_version == NATIVE_ROOT_PROTOCOL_VERSION);
    ensure!(value.function_id == function.gc_frame.function_id);
    ensure!(value.root_slot_count == 0 && function.gc_frame.root_slot_count == 0);
    ensure!(
        value.work_unit_version == 1,
        "unknown native work-unit accounting version"
    );
    ensure!(
        value.max_work_units_per_poll == core_ir_lowering::MAX_NATIVE_WORK_UNITS_PER_POLL,
        "native metadata max-work chunk differs from the generated poll sites"
    );
    ensure!(
        value.reserved == 0,
        "OGM-67 metadata reserved word must be zero"
    );
    let expected = [
        execution_safepoint_id(function, "FunctionEntry", Some("entry"), None, None)?,
        execution_safepoint_id(
            function,
            "ControlFlowEdge",
            Some("entry"),
            None,
            Some("loop"),
        )?,
        execution_safepoint_id(function, "BlockEntry", Some("loop"), None, None)?,
        execution_safepoint_id(
            function,
            "ControlFlowEdge",
            Some("loop"),
            None,
            Some("body"),
        )?,
        execution_safepoint_id(
            function,
            "InstructionAfter",
            Some("body"),
            Some("increment"),
            None,
        )?,
        execution_safepoint_id(
            function,
            "InstructionAfter",
            Some("body"),
            Some("convert_increment"),
            None,
        )?,
        execution_safepoint_id(
            function,
            "ControlFlowEdge",
            Some("body"),
            None,
            Some("loop"),
        )?,
        execution_safepoint_id(
            function,
            "ControlFlowEdge",
            Some("loop"),
            None,
            Some("exit"),
        )?,
        execution_safepoint_id(function, "FunctionReturn", Some("exit"), None, None)?,
        execution_safepoint_id(function, "FrameCleanup", None, None, None)?,
    ];
    ensure!(
        value.safepoints == expected,
        "OGM-67 linked poll maps differ from verified Core IR liveness"
    );
    Ok(value)
}

fn validate_metadata_value(
    value: NativeGcMetadataV1,
    function: &NativeFunction,
) -> Result<NativeGcMetadataV1> {
    ensure!(
        value.magic == *b"OGMGC01\0",
        "linked object has no OGMGC01 metadata"
    );
    ensure!(
        value.struct_size as usize == size_of::<NativeGcMetadataV1>(),
        "native GC metadata size mismatch: {}",
        value.struct_size
    );
    ensure!(
        value.protocol_version == NATIVE_ROOT_PROTOCOL_VERSION,
        "native GC protocol version mismatch"
    );
    ensure!(value.function_id == function.gc_frame.function_id);
    ensure!(value.root_slot_count == function.gc_frame.root_slot_count);
    ensure!(value.safepoint_count as usize == function.gc_frame.safepoints.len());
    ensure!(
        value.safepoint_count == 5,
        "single-operation proof expects five safepoints"
    );
    for (record, expected) in value.maps.iter().zip(&function.gc_frame.safepoints) {
        ensure!(record.struct_size == size_of::<InlineSafepointV1>() as u32);
        ensure!(record.safepoint_id == expected.id);
        ensure!(record.reserved == 0);
        ensure!(record.live_slot_count as usize == expected.live_slots.len());
        ensure!(record.live_slot_count <= 2);
        for (index, slot) in expected.live_slots.iter().enumerate() {
            ensure!(record.live_slots[index] == *slot);
        }
    }
    Ok(value)
}

fn validate_linked_metadata(function: &NativeFunction) -> Result<NativeGcMetadataV1> {
    // SAFETY: the linked object defines this immutable, aligned data symbol.
    let value = unsafe { ptr::read(ptr::addr_of!(ogma_ogm65_native_gc_metadata)) };
    validate_metadata_value(value, function)
}

fn validate_linked_property_write_metadata(
    function: &NativeFunction,
) -> Result<NativeGcMetadataV1> {
    // SAFETY: the linked setter object defines this immutable, aligned metadata symbol.
    let value = unsafe { ptr::read(ptr::addr_of!(ogma_ogm65_property_write_gc_metadata)) };
    validate_metadata_value(value, function)
}

fn validate_linked_cfg_metadata(function: &NativeFunction) -> Result<NativeGcCfgMetadataV1> {
    // SAFETY: the linked CFG object defines this immutable, aligned data symbol.
    let value = unsafe { ptr::read(ptr::addr_of!(ogma_ogm65_cfg_gc_metadata)) };
    ensure!(
        value.magic == *b"OGMGC01\0",
        "linked CFG object has no OGMGC01 metadata"
    );
    ensure!(
        value.struct_size as usize == size_of::<NativeGcCfgMetadataV1>(),
        "CFG native GC metadata size mismatch: {}",
        value.struct_size
    );
    ensure!(value.protocol_version == NATIVE_ROOT_PROTOCOL_VERSION);
    ensure!(value.function_id == function.gc_frame.function_id);
    ensure!(value.root_slot_count == function.gc_frame.root_slot_count);
    ensure!(value.root_slot_count == 4);
    ensure!(value.safepoint_count as usize == function.gc_frame.safepoints.len());
    ensure!(
        value.safepoint_count == 10,
        "CFG join proof expects ten safepoints"
    );
    for (record, expected) in value.maps.iter().zip(&function.gc_frame.safepoints) {
        ensure!(record.struct_size == size_of::<InlineSafepointV1>() as u32);
        ensure!(record.safepoint_id == expected.id);
        ensure!(record.reserved == 0);
        ensure!(record.live_slot_count as usize == expected.live_slots.len());
        ensure!(record.live_slot_count <= 1);
        for (index, slot) in expected.live_slots.iter().enumerate() {
            ensure!(record.live_slots[index] == *slot);
        }
    }
    Ok(value)
}

/// Owns all pointer targets referenced by the versioned native frame descriptor.
struct RuntimeFrameDescriptor {
    _live_slots: Vec<Vec<u32>>,
    _maps: Vec<OgmaNativeSafepointMapV1>,
    descriptor: OgmaNativeFrameDescriptorV1,
}

impl RuntimeFrameDescriptor {
    fn new(function: &NativeFunction) -> Result<Self> {
        let _live_slots = function
            .gc_frame
            .safepoints
            .iter()
            .map(|map| map.live_slots.clone())
            .collect::<Vec<_>>();
        let _maps = function
            .gc_frame
            .safepoints
            .iter()
            .enumerate()
            .map(|(index, map)| OgmaNativeSafepointMapV1 {
                struct_size: size_of::<OgmaNativeSafepointMapV1>() as u32,
                safepoint_id: map.id,
                live_slot_count: map.live_slots.len() as u32,
                reserved: 0,
                live_slots: if map.live_slots.is_empty() {
                    ptr::null()
                } else {
                    _live_slots[index].as_ptr()
                },
            })
            .collect::<Vec<_>>();
        let descriptor = OgmaNativeFrameDescriptorV1 {
            struct_size: size_of::<OgmaNativeFrameDescriptorV1>() as u32,
            protocol_version: NATIVE_ROOT_PROTOCOL_VERSION,
            function_id: function.gc_frame.function_id,
            root_slot_count: function.gc_frame.root_slot_count,
            safepoint_count: _maps.len() as u32,
            safepoints: _maps.as_ptr(),
        };
        Ok(Self {
            _live_slots,
            _maps,
            descriptor,
        })
    }
}

fn create_unclosed_native_frame(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    function: &NativeFunction,
    frame_out: &mut OgmaNativeFrameHandle,
) -> OgmaStatus {
    let descriptor = match RuntimeFrameDescriptor::new(function) {
        Ok(value) => value,
        Err(_) => return OgmaStatus::INTERNAL_ERROR,
    };
    let entry = function
        .gc_frame
        .safepoints
        .iter()
        .find(|map| format!("{:?}", map.kind) == "FunctionEntry");
    let Some(entry) = entry else {
        return OgmaStatus::INVALID_ARGUMENT;
    };
    let mut roots = [
        OgmaNativeRootSlotV1 {
            slot: 0,
            ..OgmaNativeRootSlotV1::default()
        },
        OgmaNativeRootSlotV1 {
            slot: 1,
            ..OgmaNativeRootSlotV1::default()
        },
    ];
    // SAFETY: Runtime/Context are active for this callback; output is local.
    let status = unsafe { ogma_context_create_object(runtime, &context, &mut roots[0].value) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: descriptor, root handles and frame output remain valid for registration.
    let status = unsafe {
        ogma_native_frame_enter(
            runtime,
            &context,
            &descriptor.descriptor,
            entry.id,
            roots.as_ptr(),
            1,
            frame_out,
        )
    };
    if status != OgmaStatus::OK {
        return status;
    }
    // The native frame is now the only root for this object. Remove the original
    // callback handle before collecting so the test cannot pass through a host-root leak.
    let status = unsafe { ogma_context_release_value(runtime, &context, &roots[0].value) };
    if status != OgmaStatus::OK {
        return status;
    }
    // Collect through the Runtime while the native frame remains registered. If the
    // shadow-root map is wrong, the object is reclaimed and the inspection retain fails.
    let status = unsafe { ogma_context_collect_unrooted(runtime, context) };
    if status != OgmaStatus::OK {
        return status;
    }

    // Simulate a debugger/inspector pausing at the published safepoint: materialize
    // an independent callback handle from the native shadow-root, then release it.
    // This proves the root remains resolvable after the forced collection without
    // exposing a raw managed pointer or letting the inspection handle escape the callback.
    let mut inspected = OgmaHandle::default();
    let status =
        unsafe { ogma_native_frame_retain_root(runtime, &context, frame_out, 0, &mut inspected) };
    if status != OgmaStatus::OK {
        return status;
    }
    unsafe { ogma_context_release_value(runtime, &context, &inspected) }
}

unsafe extern "C-unwind" fn native_gc_callback(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    arguments: *const OgmaHandle,
    arguments_len: usize,
    completion: *mut OgmaCompletion,
    user_data: *mut c_void,
) -> OgmaStatus {
    let is_property_write = user_data
        == ptr::addr_of!(PROPERTY_WRITE_MODE)
            .cast_mut()
            .cast::<c_void>();
    if completion.is_null()
        || arguments_len > if is_property_write { 2 } else { 1 }
        || (arguments_len != 0 && arguments.is_null())
    {
        if user_data
            == ptr::addr_of!(PROPERTY_READ_MODE)
                .cast_mut()
                .cast::<c_void>()
        {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=callback_guard completion_null={} arguments_len={} arguments_null={}",
                completion.is_null(),
                arguments_len,
                arguments.is_null()
            );
        }
        return OgmaStatus::INVALID_ARGUMENT;
    }
    if user_data
        == ptr::addr_of!(PROPERTY_READ_MODE)
            .cast_mut()
            .cast::<c_void>()
    {
        if arguments_len != 1 {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=argument_count actual={arguments_len} expected=1"
            );
            return OgmaStatus::INVALID_ARGUMENT;
        }
        eprintln!("OGM66_PROPERTY_CALLBACK_STAGE entered arguments_len={arguments_len}");

        // Exercise the public ABI input contract before the successful native call.
        // Invalid UTF-8 must be rejected before Runtime property-key interning.
        let invalid_utf8_key = [0xff_u8];
        let mut rejected_key_value = OgmaHandle::default();
        // SAFETY: Runtime/Context and receiver handle belong to the active callback;
        // the key and output buffers remain readable/writable for the synchronous call.
        let invalid_utf8_status = unsafe {
            ogma_context_get_property(
                runtime,
                &context,
                arguments,
                invalid_utf8_key.as_ptr(),
                invalid_utf8_key.len(),
                &mut rejected_key_value,
            )
        };
        if invalid_utf8_status != OgmaStatus::INVALID_ARGUMENT {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=invalid_utf8 actual={invalid_utf8_status:?} expected=INVALID_ARGUMENT"
            );
            return OgmaStatus::INTERNAL_ERROR;
        }

        // Oversized lengths are rejected before dereferencing the supplied key pointer.
        // SAFETY: the function validates the length before reading key_utf8.
        let oversized_key_status = unsafe {
            ogma_context_get_property(
                runtime,
                &context,
                arguments,
                ptr::null(),
                MAX_C_PROPERTY_KEY_BYTES + 1,
                &mut rejected_key_value,
            )
        };
        if oversized_key_status != OgmaStatus::INVALID_ARGUMENT {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=oversized_key actual={oversized_key_status:?} expected=INVALID_ARGUMENT"
            );
            return OgmaStatus::INTERNAL_ERROR;
        }

        // A primitive receiver must follow the same Runtime type-error path as
        // the portable property operation, rather than being treated as a stale handle.
        let mut primitive_receiver = OgmaHandle::default();
        let primitive_status =
            unsafe { ogma_context_create_number(runtime, context, 7.0, &mut primitive_receiver) };
        if primitive_status != OgmaStatus::OK {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=primitive_create actual={primitive_status:?}"
            );
            return primitive_status;
        }
        let property_key = b"score";
        let mut primitive_property = OgmaHandle::default();
        let primitive_read_status = unsafe {
            ogma_context_get_property(
                runtime,
                &context,
                &primitive_receiver,
                property_key.as_ptr(),
                property_key.len(),
                &mut primitive_property,
            )
        };
        let release_status =
            unsafe { ogma_context_release_value(runtime, &context, &primitive_receiver) };
        if release_status != OgmaStatus::OK {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=primitive_release actual={release_status:?}"
            );
            return release_status;
        }
        if primitive_read_status != OgmaStatus::TYPE_MISMATCH {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=primitive_read actual={primitive_read_status:?} expected=TYPE_MISMATCH"
            );
            return OgmaStatus::INTERNAL_ERROR;
        }

        // Isolate the public ABI helper from generated native code before
        // entering the native probe. This confirms the real callback receiver
        // and the shared Runtime can resolve the expected own data property.
        let mut direct_property_handle = OgmaHandle::default();
        let direct_property_status = unsafe {
            ogma_context_get_property(
                runtime,
                &context,
                arguments,
                property_key.as_ptr(),
                property_key.len(),
                &mut direct_property_handle,
            )
        };
        if direct_property_status != OgmaStatus::OK {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=direct_property_read actual={direct_property_status:?}"
            );
            return direct_property_status;
        }
        let mut direct_property_number = 0.0;
        let direct_number_status = unsafe {
            ogma_context_get_number(
                runtime,
                context,
                direct_property_handle,
                &mut direct_property_number,
            )
        };
        let direct_release_status =
            unsafe { ogma_context_release_value(runtime, &context, &direct_property_handle) };
        if direct_number_status != OgmaStatus::OK {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=direct_property_number actual={direct_number_status:?}"
            );
            return direct_number_status;
        }
        if direct_release_status != OgmaStatus::OK {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=direct_property_release actual={direct_release_status:?}"
            );
            return direct_release_status;
        }
        if direct_property_number != 42.0 {
            eprintln!(
                "OGM66_PROPERTY_CALLBACK_FAILURE stage=direct_property_value actual={direct_property_number}"
            );
            return OgmaStatus::INTERNAL_ERROR;
        }
        eprintln!(
            "OGM66_PROPERTY_CALLBACK_STAGE direct_property_read_ok value={direct_property_number}"
        );

        let property_function = match lower_native_gc_property_function() {
            Ok(function) => function,
            Err(error) => {
                eprintln!(
                    "OGM66_PROPERTY_CALLBACK_FAILURE stage=lower_property_function error={error:#}"
                );
                return OgmaStatus::INTERNAL_ERROR;
            }
        };
        let descriptor = match RuntimeFrameDescriptor::new(&property_function) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("OGM66_PROPERTY_CALLBACK_FAILURE stage=frame_descriptor error={error:#}");
                return OgmaStatus::INTERNAL_ERROR;
            }
        };
        let mut roots = [
            OgmaNativeRootSlotV1 {
                slot: 0,
                ..OgmaNativeRootSlotV1::default()
            },
            OgmaNativeRootSlotV1 {
                slot: 1,
                ..OgmaNativeRootSlotV1::default()
            },
        ];
        // SAFETY: the callback ABI supplies one rooted managed object handle.
        roots[0].value = unsafe { *arguments };
        let mut frame = OgmaNativeFrameHandle::default();
        let mut result_handle = OgmaHandle::default();
        // SAFETY: descriptor and root/output storage live through the synchronous entry.
        let status = unsafe {
            ogma_ogm65_property_probe(
                runtime.cast::<c_void>(),
                &context,
                &descriptor.descriptor,
                roots.as_mut_ptr(),
                &mut frame,
                &mut result_handle,
            )
        };
        if status != OgmaStatus::OK {
            if status.0 & 0xffff_0000 == 0x4f47_0000 {
                let helper_stage = (status.0 >> 8) & 0xff;
                let original_status = OgmaStatus(status.0 & 0xff);
                eprintln!(
                    "OGM66_PROPERTY_CALLBACK_FAILURE stage=native_entry helper_stage={helper_stage} status={original_status:?}"
                );
                return original_status;
            }
            eprintln!("OGM66_PROPERTY_CALLBACK_FAILURE stage=native_entry status={status:?}");
            return status;
        }
        eprintln!("OGM66_PROPERTY_CALLBACK_STAGE native_entry_ok");
        // SAFETY: the callback supplied writable completion storage.
        unsafe {
            completion.write(OgmaCompletion {
                kind: COMPLETION_NORMAL,
                reserved: 0,
                value: result_handle,
            });
        }
        return OgmaStatus::OK;
    }

    let function = match lower_native_gc_function() {
        Ok(function) => function,
        Err(_) => return OgmaStatus::INTERNAL_ERROR,
    };

    if user_data == ptr::addr_of!(FAIL_MODE).cast_mut().cast::<c_void>() {
        let mut frame = OgmaNativeFrameHandle::default();
        let status = create_unclosed_native_frame(runtime, context, &function, &mut frame);
        if status != OgmaStatus::OK {
            return status;
        }
        // A JavaScript Throw is a valid script completion, not a callback transport error.
        // The callback guard must still unregister this intentionally unclosed native frame.
        let mut thrown = OgmaHandle::default();
        // SAFETY: Runtime/Context are active for this callback and output is local.
        let create_status = unsafe { ogma_context_create_object(runtime, &context, &mut thrown) };
        if create_status != OgmaStatus::OK {
            return create_status;
        }
        // SAFETY: callback supplied writable completion storage.
        unsafe {
            completion.write(OgmaCompletion {
                kind: COMPLETION_THROW,
                reserved: 0,
                value: thrown,
            });
        }
        return OgmaStatus::OK;
    }

    if user_data
        == ptr::addr_of!(CALLBACK_ERROR_MODE)
            .cast_mut()
            .cast::<c_void>()
    {
        let mut frame = OgmaNativeFrameHandle::default();
        let status = create_unclosed_native_frame(runtime, context, &function, &mut frame);
        if status != OgmaStatus::OK {
            return status;
        }
        let mut temporary = OgmaHandle::default();
        // Return a transport error only after a forced GC with the frame active.
        // ActiveCContextGuard must unwind both the temporary callback handle and frame.
        let status = unsafe { ogma_context_create_object(runtime, &context, &mut temporary) };
        if status != OgmaStatus::OK {
            return status;
        }
        return OgmaStatus::CALLBACK_ERROR;
    }

    if user_data == ptr::addr_of!(PANIC_MODE).cast_mut().cast::<c_void>() {
        let mut frame = OgmaNativeFrameHandle::default();
        let status = create_unclosed_native_frame(runtime, context, &function, &mut frame);
        if status != OgmaStatus::OK {
            return status;
        }
        let mut temporary = OgmaHandle::default();
        // This allocation happens after a forced collection while the native frame is active.
        // The callback scope must release its handle and the frame root during unwind.
        let status = unsafe { ogma_context_create_object(runtime, &context, &mut temporary) };
        if status != OgmaStatus::OK {
            return status;
        }
        panic!("intentional OGM-65 callback unwind after native-frame GC and allocation");
    }

    if user_data == ptr::addr_of!(CFG_LEFT_MODE).cast_mut().cast::<c_void>()
        || user_data == ptr::addr_of!(CFG_RIGHT_MODE).cast_mut().cast::<c_void>()
    {
        if arguments_len != 1 {
            return OgmaStatus::INVALID_ARGUMENT;
        }
        let cfg_function = match lower_native_gc_join_function() {
            Ok(value) => value,
            Err(_) => return OgmaStatus::INTERNAL_ERROR,
        };
        let cfg_descriptor = match RuntimeFrameDescriptor::new(&cfg_function) {
            Ok(value) => value,
            Err(_) => return OgmaStatus::INTERNAL_ERROR,
        };
        let mut roots = [
            OgmaNativeRootSlotV1 {
                slot: 0,
                ..OgmaNativeRootSlotV1::default()
            },
            OgmaNativeRootSlotV1 {
                slot: 1,
                ..OgmaNativeRootSlotV1::default()
            },
            OgmaNativeRootSlotV1 {
                slot: 2,
                ..OgmaNativeRootSlotV1::default()
            },
            OgmaNativeRootSlotV1 {
                slot: 3,
                ..OgmaNativeRootSlotV1::default()
            },
        ];
        // The object is a real closure-captured managed reference from the interpreter.
        // SAFETY: callback ABI provides one readable handle when arguments_len == 1.
        roots[0].value = unsafe { *arguments };
        let mut frame = OgmaNativeFrameHandle::default();
        let mut result_handle = OgmaHandle::default();
        let (left, right) = if user_data == ptr::addr_of!(CFG_LEFT_MODE).cast_mut().cast::<c_void>()
        {
            (0.0, 0.0)
        } else {
            (1.0, 0.0)
        };
        // SAFETY: descriptor/root arrays and outputs stay alive for the entire generated call.
        let status = unsafe {
            ogma_ogm65_cfg_join_probe(
                runtime.cast::<c_void>(),
                &context,
                &cfg_descriptor.descriptor,
                roots.as_mut_ptr(),
                &mut frame,
                &mut result_handle,
                left,
                right,
            )
        };
        if status != OgmaStatus::OK {
            return status;
        }
        // SAFETY: the callback supplied writable completion storage.
        unsafe {
            completion.write(OgmaCompletion {
                kind: COMPLETION_NORMAL,
                reserved: 0,
                value: result_handle,
            });
        }
        return OgmaStatus::OK;
    }

    let descriptor = match RuntimeFrameDescriptor::new(&function) {
        Ok(value) => value,
        Err(_) => return OgmaStatus::INTERNAL_ERROR,
    };
    let mut roots = [
        OgmaNativeRootSlotV1 {
            slot: 0,
            ..OgmaNativeRootSlotV1::default()
        },
        OgmaNativeRootSlotV1 {
            slot: 1,
            ..OgmaNativeRootSlotV1::default()
        },
    ];
    let mut frame = OgmaNativeFrameHandle::default();
    let mut result_handle = OgmaHandle::default();

    // The object comes from a JavaScript closure's captured lexical environment.
    // Copy its callback-scoped handle into slot zero; the generated code will transfer
    // it into the native frame before releasing the transient handle.
    if arguments_len != 1 {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // SAFETY: the callback ABI provides one readable handle for arguments_len == 1.
    roots[0].value = unsafe { *arguments };
    // Create and immediately unroot a dead object so the first generated GC safepoint
    // proves that the native root map is precise rather than conservatively retaining all.
    let mut garbage = OgmaHandle::default();
    // SAFETY: Runtime/Context are active for this callback and output is local.
    let status = unsafe { ogma_context_create_object(runtime, &context, &mut garbage) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: Runtime/Context are active and this handle belongs to this callback frame.
    let status = unsafe { ogma_context_release_value(runtime, &context, &garbage) };
    if status != OgmaStatus::OK {
        return status;
    }

    // SAFETY: descriptor storage, root slots, frame and result handles remain writable/alive
    // for the complete generated native call. Its metadata is checked against this exact plan.
    let status = unsafe {
        ogma_ogm65_gc_probe(
            runtime.cast::<c_void>(),
            &context,
            &descriptor.descriptor,
            roots.as_mut_ptr(),
            &mut frame,
            &mut result_handle,
        )
    };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: caller supplied writable completion storage.
    unsafe {
        completion.write(OgmaCompletion {
            kind: COMPLETION_NORMAL,
            reserved: 0,
            value: result_handle,
        });
    }
    OgmaStatus::OK
}

unsafe extern "C-unwind" fn native_execution_callback(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    arguments: *const OgmaHandle,
    arguments_len: usize,
    completion: *mut OgmaCompletion,
    user_data: *mut c_void,
) -> OgmaStatus {
    if completion.is_null() || arguments.is_null() || arguments_len != 3 {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    if user_data.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // SAFETY: registration keeps the callback configuration alive until unregistration.
    let config = unsafe { &*user_data.cast::<NativeExecutionCallbackConfig>() };
    if config.descriptor.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let descriptor = config.descriptor;

    let mut start = 0.0;
    let mut limit = 0.0;
    let mut step = 0.0;
    // SAFETY: the host callback ABI supplies three readable, callback-rooted Number handles.
    let status = unsafe { ogma_context_get_number(runtime, context, *arguments, &mut start) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: argument index one is in range because arguments_len == 3.
    let status =
        unsafe { ogma_context_get_number(runtime, context, *arguments.add(1), &mut limit) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: argument index two is in range because arguments_len == 3.
    let status = unsafe { ogma_context_get_number(runtime, context, *arguments.add(2), &mut step) };
    if status != OgmaStatus::OK {
        return status;
    }

    let measure = config.measure_overhead;
    let samples = if measure { 7_u32 } else { 1_u32 };
    let mut baseline_total_ns = 0_u128;
    let mut native_total_ns = 0_u128;
    let mut total_poll_count = 0_u64;
    let mut final_value = start;
    let mut final_interruption = 0_u32;

    for _ in 0..samples {
        let mut baseline_value = start;
        if measure {
            let baseline_started = Instant::now();
            // SAFETY: the linked baseline has a stable four-argument C ABI.
            let baseline_status =
                unsafe { ogma_ogm67_native_loop_baseline(start, limit, step, &mut baseline_value) };
            baseline_total_ns =
                baseline_total_ns.saturating_add(baseline_started.elapsed().as_nanos());
            if baseline_status != OgmaStatus::OK {
                return baseline_status;
            }
        }

        let mut frame = OgmaNativeFrameHandle::default();
        let mut out_value = start;
        let mut out_interruption = 0_u32;
        let mut poll_count = 0_u64;
        NATIVE_EXECUTION_CALLBACK_STARTED.store(true, Ordering::Release);
        let native_started = Instant::now();
        // SAFETY: the metadata-derived maps, Runtime frame descriptor and outputs
        // remain alive for the complete generated synchronous entry call.
        let status = unsafe {
            ogma_ogm67_native_loop_probe(
                runtime.cast::<c_void>(),
                &context,
                descriptor,
                &mut frame,
                start,
                limit,
                step,
                &mut out_value,
                &mut out_interruption,
                &mut poll_count,
            )
        };
        native_total_ns = native_total_ns.saturating_add(native_started.elapsed().as_nanos());
        if status != OgmaStatus::OK {
            return status;
        }
        if measure && out_value != baseline_value {
            return OgmaStatus::INTERNAL_ERROR;
        }
        final_value = out_value;
        final_interruption = out_interruption;
        total_poll_count = total_poll_count.saturating_add(poll_count);
        if final_interruption != 0 {
            break;
        }
    }

    NATIVE_EXECUTION_LAST_POLL_COUNT.store(total_poll_count, Ordering::Release);
    if measure {
        let incremental_ns = native_total_ns.saturating_sub(baseline_total_ns);
        let metrics = serde_json::json!({
            "samples": samples,
            "iterations_per_sample": limit - start,
            "baseline_total_ns": baseline_total_ns,
            "polled_total_ns": native_total_ns,
            "poll_calls": total_poll_count,
            "estimated_incremental_ns_per_poll": if total_poll_count == 0 {
                0
            } else {
                incremental_ns / u128::from(total_poll_count)
            },
            "measurement_scope": "generated native helper calls, map publication, frame enter/leave and branch checks; excludes process startup"
        });
        println!("OGM67_NATIVE_EXECUTION_METRICS {}", metrics);
    }

    if final_interruption != 0 {
        // Return an existing callback-rooted argument; sticky ExecutionState
        // interruption is observed by the interpreter immediately after callback exit.
        // SAFETY: arguments[0] remains rooted for this active callback.
        unsafe {
            completion.write(OgmaCompletion {
                kind: COMPLETION_NORMAL,
                reserved: 0,
                value: *arguments,
            });
        }
        return OgmaStatus::OK;
    }

    let mut result_handle = OgmaHandle::default();
    // SAFETY: active Runtime/Context and writable local output belong to this callback.
    let status =
        unsafe { ogma_context_create_number(runtime, context, final_value, &mut result_handle) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: the host dispatcher supplied writable completion storage.
    unsafe {
        completion.write(OgmaCompletion {
            kind: COMPLETION_NORMAL,
            reserved: 0,
            value: result_handle,
        });
    }
    OgmaStatus::OK
}

unsafe extern "C-unwind" fn native_property_write_callback(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    arguments: *const OgmaHandle,
    arguments_len: usize,
    completion: *mut OgmaCompletion,
    user_data: *mut c_void,
) -> OgmaStatus {
    if runtime.is_null()
        || completion.is_null()
        || arguments.is_null()
        || arguments_len != 2
        || user_data
            != ptr::addr_of!(PROPERTY_WRITE_MODE)
                .cast_mut()
                .cast::<c_void>()
    {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // SAFETY: the Runtime dispatcher supplies exactly two callback-scoped handles.
    let arguments = unsafe { std::slice::from_raw_parts(arguments, 2) };
    let receiver = arguments[0];
    let assigned = arguments[1];
    let key = b"score";

    let invalid_utf8_key = [0xff_u8];
    let invalid_utf8 = unsafe {
        ogma_context_set_property(
            runtime,
            &context,
            &receiver,
            &assigned,
            invalid_utf8_key.as_ptr(),
            invalid_utf8_key.len(),
        )
    };
    if invalid_utf8 != OgmaStatus::INVALID_ARGUMENT {
        return OgmaStatus::INTERNAL_ERROR;
    }
    let oversized = unsafe {
        ogma_context_set_property(
            runtime,
            &context,
            &receiver,
            &assigned,
            ptr::null(),
            MAX_C_PROPERTY_KEY_BYTES + 1,
        )
    };
    if oversized != OgmaStatus::INVALID_ARGUMENT {
        return OgmaStatus::INTERNAL_ERROR;
    }

    let mut primitive_receiver = OgmaHandle::default();
    let create_status =
        unsafe { ogma_context_create_number(runtime, context, 7.0, &mut primitive_receiver) };
    if create_status != OgmaStatus::OK {
        return create_status;
    }
    let primitive_status = unsafe {
        ogma_context_set_property(
            runtime,
            &context,
            &primitive_receiver,
            &assigned,
            key.as_ptr(),
            key.len(),
        )
    };
    let release_status =
        unsafe { ogma_context_release_value(runtime, &context, &primitive_receiver) };
    if release_status != OgmaStatus::OK {
        return release_status;
    }
    if primitive_status != OgmaStatus::TYPE_MISMATCH {
        return OgmaStatus::INTERNAL_ERROR;
    }

    let mut stale_value = OgmaHandle::default();
    let create_status =
        unsafe { ogma_context_create_number(runtime, context, 123.0, &mut stale_value) };
    if create_status != OgmaStatus::OK {
        return create_status;
    }
    let release_status = unsafe { ogma_context_release_value(runtime, &context, &stale_value) };
    if release_status != OgmaStatus::OK {
        return release_status;
    }
    let stale_status = unsafe {
        ogma_context_set_property(
            runtime,
            &context,
            &receiver,
            &stale_value,
            key.as_ptr(),
            key.len(),
        )
    };
    if stale_status != OgmaStatus::STALE_HANDLE {
        return OgmaStatus::INTERNAL_ERROR;
    }

    let function = match lower_native_gc_property_write_function() {
        Ok(function) => function,
        Err(error) => {
            eprintln!("OGM52_PROPERTY_WRITE_FAILURE stage=lower error={error:#}");
            return OgmaStatus::INTERNAL_ERROR;
        }
    };
    let linked_metadata = match validate_linked_property_write_metadata(&function) {
        Ok(metadata) => metadata,
        Err(error) => {
            eprintln!("OGM52_PROPERTY_WRITE_FAILURE stage=metadata error={error:#}");
            return OgmaStatus::INTERNAL_ERROR;
        }
    };
    if linked_metadata.root_slot_count != 3
        || linked_metadata.maps[0].live_slots[..2] != [0, 1]
        || linked_metadata.maps[1].live_slots[..2] != [0, 1]
        || linked_metadata.maps[2].live_slots[0] != 2
        || linked_metadata.maps[3].live_slots[0] != 2
        || linked_metadata.maps[4].live_slot_count != 0
    {
        eprintln!("OGM52_PROPERTY_WRITE_FAILURE stage=metadata_liveness_mismatch");
        return OgmaStatus::INTERNAL_ERROR;
    }
    let descriptor = match RuntimeFrameDescriptor::new(&function) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("OGM52_PROPERTY_WRITE_FAILURE stage=descriptor error={error:#}");
            return OgmaStatus::INTERNAL_ERROR;
        }
    };
    let mut roots = [
        OgmaNativeRootSlotV1 {
            slot: 0,
            value: receiver,
            reserved: 0,
        },
        OgmaNativeRootSlotV1 {
            slot: 1,
            value: assigned,
            reserved: 0,
        },
        OgmaNativeRootSlotV1 {
            slot: 2,
            ..OgmaNativeRootSlotV1::default()
        },
    ];
    let mut frame = OgmaNativeFrameHandle::default();
    let mut result_handle = OgmaHandle::default();
    // SAFETY: the exact descriptor and all callback handle storage remain valid for
    // this synchronous generated entry; its Runtime helper publishes the precise roots.
    let status = unsafe {
        ogma_ogm65_property_write_probe(
            runtime.cast::<c_void>(),
            &context,
            &descriptor.descriptor,
            roots.as_mut_ptr(),
            &mut frame,
            &mut result_handle,
        )
    };
    if status != OgmaStatus::OK {
        if status.0 & 0xffff_0000 == 0x4f47_0000 {
            let stage = (status.0 >> 8) & 0xff;
            let original = OgmaStatus(status.0 & 0xff);
            eprintln!(
                "OGM52_PROPERTY_WRITE_FAILURE stage=native_entry helper_stage={stage} status={original:?}"
            );
            return original;
        }
        return status;
    }
    // SAFETY: the Runtime dispatcher supplied writable completion storage and the
    // returned assigned-value handle is still callback-scoped.
    unsafe {
        completion.write(OgmaCompletion {
            kind: COMPLETION_NORMAL,
            reserved: 0,
            value: result_handle,
        });
    }
    OgmaStatus::OK
}

fn host_descriptor(
    function_id: u64,
    name: &[u8],
    user_data: *mut c_void,
) -> OgmaHostFunctionDescriptor {
    let mut name_buffer = [0_u8; 128];
    name_buffer[..name.len()].copy_from_slice(name);
    OgmaHostFunctionDescriptor {
        struct_size: size_of::<OgmaHostFunctionDescriptor>() as u32,
        descriptor_version: 1,
        abi_major: ABI_VERSION,
        abi_minor: ABI_MINOR,
        reserved: 0,
        function_id,
        name: name_buffer,
        name_len: name.len() as u16,
        reserved_name: 0,
        signature: SIGNATURE_GENERIC,
        signature_id: SIGNATURE_ID_GENERIC,
        effects: EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW,
        reserved_effects: 0,
        required_capabilities: 0,
        primitive_f64_thunk: None,
        number_handle_f64_thunk: None,
        generic_callback: Some(native_gc_callback),
        user_data,
    }
}

/// Owns the exact Core IR-derived root maps consumed by the generated OGM-66 entry.
struct NativeTransitionFrameDescriptor {
    _live_slots: Vec<Box<[u32]>>,
    _maps: Box<[OgmaNativeSafepointMapV1]>,
    descriptor: OgmaNativeFrameDescriptorV1,
}

impl NativeTransitionFrameDescriptor {
    fn new(plan: &NativeReentrantCallPlan) -> Self {
        let _live_slots = plan
            .ordered_safepoints
            .iter()
            .map(|map| map.live_slots.clone().into_boxed_slice())
            .collect::<Vec<_>>();
        let _maps = plan
            .ordered_safepoints
            .iter()
            .zip(&_live_slots)
            .map(|(map, live_slots)| OgmaNativeSafepointMapV1 {
                struct_size: size_of::<OgmaNativeSafepointMapV1>() as u32,
                safepoint_id: map.id,
                live_slot_count: map.live_slots.len() as u32,
                reserved: 0,
                live_slots: live_slots.as_ptr(),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let descriptor = OgmaNativeFrameDescriptorV1 {
            struct_size: size_of::<OgmaNativeFrameDescriptorV1>() as u32,
            protocol_version: NATIVE_ROOT_PROTOCOL_VERSION,
            function_id: plan.function_id,
            root_slot_count: plan.root_slot_count,
            safepoint_count: _maps.len() as u32,
            safepoints: _maps.as_ptr(),
        };
        Self {
            _live_slots,
            _maps,
            descriptor,
        }
    }
}

struct NativeTransitionCallbackState {
    plan: NativeReentrantCallPlan,
    descriptor: NativeTransitionFrameDescriptor,
}

impl NativeTransitionCallbackState {
    fn new(plan: NativeReentrantCallPlan) -> Self {
        let descriptor = NativeTransitionFrameDescriptor::new(&plan);
        Self { plan, descriptor }
    }
}

unsafe extern "C" {
    static ogma_ogm66_native_call_metadata: [u8; 232];
    static ogma_ogm66_native_construct_metadata: [u8; 232];
    static ogma_ogm66_native_host_call_metadata: [u8; 240];

    fn ogma_ogm66_native_construct_probe(
        runtime: *const c_void,
        context: *const OgmaContextHandle,
        descriptor: *const OgmaNativeFrameDescriptorV1,
        roots: *mut OgmaNativeRootSlotV1,
        frame_out: *mut OgmaNativeFrameHandle,
        callee: *const OgmaHandle,
        this_value: *const OgmaHandle,
        arguments: *const OgmaHandle,
        arguments_len: u64,
        completion: *mut OgmaExecutionCompletionV1,
        result_root: *mut OgmaNativeRootSlotV1,
    ) -> OgmaStatus;

    fn ogma_ogm66_native_call_probe(
        runtime: *const c_void,
        context: *const OgmaContextHandle,
        descriptor: *const OgmaNativeFrameDescriptorV1,
        roots: *mut OgmaNativeRootSlotV1,
        frame_out: *mut OgmaNativeFrameHandle,
        callee: *const OgmaHandle,
        this_value: *const OgmaHandle,
        arguments: *const OgmaHandle,
        arguments_len: u64,
        completion: *mut OgmaExecutionCompletionV1,
        result_root: *mut OgmaNativeRootSlotV1,
    ) -> OgmaStatus;

    fn ogma_ogm66_native_host_call_probe(
        runtime: *const c_void,
        context: *const OgmaContextHandle,
        descriptor: *const OgmaNativeFrameDescriptorV1,
        roots: *mut OgmaNativeRootSlotV1,
        frame_out: *mut OgmaNativeFrameHandle,
        arguments: *const OgmaHandle,
        arguments_len: u64,
        completion: *mut OgmaExecutionCompletionV1,
        result_root: *mut OgmaNativeRootSlotV1,
    ) -> OgmaStatus;
}

/// The generated object imports this adapter and reaches the public ABI 1.2
/// function-call entry while its own native shadow-root frame is active.
#[unsafe(no_mangle)]
unsafe extern "C" fn ogma_ogm66_context_call_adapter(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    callee: *const OgmaHandle,
    this_value: *const OgmaHandle,
    arguments: *const OgmaHandle,
    arguments_len: u64,
    completion: *mut OgmaExecutionCompletionV1,
) -> OgmaStatus {
    if runtime.is_null()
        || context.is_null()
        || callee.is_null()
        || this_value.is_null()
        || completion.is_null()
    {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let Ok(arguments_len) = usize::try_from(arguments_len) else {
        return OgmaStatus::INVALID_ARGUMENT;
    };
    // SAFETY: the generated caller forwards handles borrowed from this active
    // host callback; ogma_context_call validates the count and callback scope.
    let status = unsafe {
        ogma_context_call(
            runtime,
            *context,
            *callee,
            *this_value,
            arguments,
            arguments_len,
            completion,
        )
    };
    if status == OgmaStatus::OK {
        // The C callback ABI has no Interrupted tag. Preserve its distinction in
        // the versioned completion record and provide a valid callback-scoped
        // handle for the native return-root handoff; the outer Runtime poll then
        // observes the sticky interruption before JavaScript resumes.
        let completion = unsafe { &mut *completion };
        if completion.struct_size as usize != size_of::<OgmaExecutionCompletionV1>()
            || completion.reserved != 0
        {
            return OgmaStatus::INVALID_COMPLETION;
        }
        if completion.kind == EXECUTION_COMPLETION_INTERRUPTED {
            completion.value = unsafe { *this_value };
        }
    }
    status
}

/// Construct through ABI 1.7 while generated native code keeps all live values rooted.
#[unsafe(no_mangle)]
unsafe extern "C" fn ogma_ogm66_context_construct_adapter(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    constructor: *const OgmaHandle,
    new_target: *const OgmaHandle,
    arguments: *const OgmaHandle,
    arguments_len: u64,
    completion: *mut OgmaExecutionCompletionV1,
) -> OgmaStatus {
    if runtime.is_null()
        || context.is_null()
        || constructor.is_null()
        || new_target.is_null()
        || completion.is_null()
    {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // The native profile admits only standard new: constructor and newTarget
    // must carry the same callback-scoped Function handle.
    // SAFETY: both pointers reference handles owned by the active native frame.
    if unsafe { *constructor } != unsafe { *new_target } {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let Ok(arguments_len) = usize::try_from(arguments_len) else {
        return OgmaStatus::INVALID_ARGUMENT;
    };
    // SAFETY: the caller forwards handles from the active native frame;
    // ABI 1.7 validates callback scope, Function-ness and constructor semantics.
    let status = unsafe {
        ogma_context_construct(
            runtime,
            *context,
            *constructor,
            arguments,
            arguments_len,
            completion,
        )
    };
    if status == OgmaStatus::OK {
        // Interrupted has no completion value. Reuse the still-rooted constructor
        // as a valid native handoff; the Runtime retains the true Interrupted tag.
        // SAFETY: the Runtime just initialized the caller-provided record.
        let completion = unsafe { &mut *completion };
        if completion.struct_size as usize != size_of::<OgmaExecutionCompletionV1>()
            || completion.reserved != 0
        {
            return OgmaStatus::INVALID_COMPLETION;
        }
        if completion.kind == EXECUTION_COMPLETION_INTERRUPTED {
            // SAFETY: constructor remains callback-scoped and rooted in this frame.
            completion.value = unsafe { *constructor };
        }
    }
    status
}

/// Invoke a static HostFunctionRegistry capability from a generated native frame.
///
/// The stable identity is embedded in verified Core IR and resolved through the
/// active Context's canonical registry by ABI 1.8. Arguments are borrowed from
/// the exact native frame roots published before this call.
#[unsafe(no_mangle)]
unsafe extern "C" fn ogma_ogm66_context_host_call_adapter(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    capability_identity: u64,
    arguments: *const OgmaHandle,
    arguments_len: u64,
    completion: *mut OgmaExecutionCompletionV1,
) -> OgmaStatus {
    if runtime.is_null() || context.is_null() || completion.is_null() || capability_identity == 0 {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    let Ok(arguments_len) = usize::try_from(arguments_len) else {
        return OgmaStatus::INVALID_ARGUMENT;
    };
    if arguments_len > 8 || (arguments_len != 0 && arguments.is_null()) {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // SAFETY: the generated entry forwards callback-scoped arguments and the
    // active Context that owns the current C host callback.
    unsafe {
        ogma_context_host_call(
            runtime,
            *context,
            capability_identity,
            arguments,
            arguments_len,
            completion,
        )
    }
}

/// Publish a callback-scoped Runtime completion handle into its exact native result slot.
#[unsafe(no_mangle)]
unsafe extern "C" fn ogma_ogm66_publish_completion_root(
    runtime: *const OgmaRuntime,
    context: *const OgmaContextHandle,
    frame: *const OgmaNativeFrameHandle,
    completion: *const OgmaExecutionCompletionV1,
    result_root: *mut OgmaNativeRootSlotV1,
    result_slot: u32,
    after_safepoint: u32,
    return_safepoint: u32,
    cleanup_safepoint: u32,
) -> OgmaStatus {
    if runtime.is_null()
        || context.is_null()
        || frame.is_null()
        || completion.is_null()
        || result_root.is_null()
    {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // SAFETY: generated code supplies active callback-scoped frame/completion storage.
    let completion = unsafe { &*completion };
    if completion.struct_size as usize != size_of::<OgmaExecutionCompletionV1>()
        || completion.reserved != 0
        || !matches!(
            completion.kind,
            EXECUTION_COMPLETION_RETURN
                | EXECUTION_COMPLETION_THROW
                | EXECUTION_COMPLETION_INTERRUPTED
        )
    {
        return OgmaStatus::INVALID_COMPLETION;
    }
    // SAFETY: result_root points to the call-boundary's dedicated writable root record.
    let result_root = unsafe { &mut *result_root };
    if result_root.slot != result_slot || result_root.reserved != 0 {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    result_root.value = completion.value;

    // Publish the result at the exact call-after map and force a real collection
    // while the result is live only through this native slot. Then publish the
    // function-return map; the input roots were retired by Core IR liveness.
    for (index, safepoint) in [after_safepoint, return_safepoint].into_iter().enumerate() {
        let flags = if index == 0 {
            NATIVE_SAFEPOINT_COLLECT
        } else {
            0
        };
        // SAFETY: result_root is one readable root record and the native frame is active.
        let status = unsafe {
            ogma_native_frame_safepoint(runtime, context, frame, safepoint, flags, result_root, 1)
        };
        if status != OgmaStatus::OK {
            return status;
        }
    }
    // SAFETY: the exact frame-cleanup map has no live references.
    unsafe {
        ogma_native_frame_safepoint(
            runtime,
            context,
            frame,
            cleanup_safepoint,
            0,
            ptr::null(),
            0,
        )
    }
}

unsafe extern "C-unwind" fn native_construct_collect_callback(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    _arguments: *const OgmaHandle,
    arguments_len: usize,
    out_completion: *mut OgmaCompletion,
    _user_data: *mut c_void,
) -> OgmaStatus {
    if runtime.is_null() || out_completion.is_null() || arguments_len != 0 {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // Force a tracing collection from inside a user constructor while the
    // generated native shadow frame is active and its entry map is published.
    // SAFETY: Runtime and Context are supplied by the active C host dispatcher.
    let status = unsafe { ogma_context_collect_unrooted(runtime, context) };
    if status != OgmaStatus::OK {
        return status;
    }
    let mut value = OgmaHandle::default();
    // SAFETY: allocate a valid callback-scoped result after collection.
    let status = unsafe { ogma_context_create_number(runtime, context, 0.0, &mut value) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: caller supplied writable completion storage.
    unsafe {
        out_completion.write(OgmaCompletion {
            kind: COMPLETION_NORMAL,
            reserved: 0,
            value,
        })
    };
    OgmaStatus::OK
}

unsafe extern "C-unwind" fn native_host_call_echo_callback(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    arguments: *const OgmaHandle,
    arguments_len: usize,
    out_completion: *mut OgmaCompletion,
    _user_data: *mut c_void,
) -> OgmaStatus {
    if runtime.is_null() || arguments.is_null() || out_completion.is_null() || arguments_len != 1 {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // The caller's native root map keeps the boxed input live across this
    // collection, even though the reentrant C callback owns no persistent root.
    let mut input = 0.0;
    // SAFETY: the single argument is callback-scoped and the native shadow frame
    // published its exact slot before entering ABI 1.8.
    let status = unsafe { ogma_context_get_number(runtime, context, *arguments, &mut input) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: collection runs inside the active host callback while native input
    // roots are published by the generated frame.
    let status = unsafe { ogma_context_collect_unrooted(runtime, context) };
    if status != OgmaStatus::OK {
        return status;
    }
    // Exercise every completion supported by the ABI 1.8 host-call bridge:
    // a normal value, a JavaScript Throw completion and a cooperative interruption.
    // These branches intentionally share the same capability identity and generated
    // native entry; unsupported capability IDs still fail closed in the Runtime.
    if input == 41.0 {
        // SAFETY: caller supplied writable completion storage. ABI 1.8 validates
        // the interruption reason and the required zero value before accepting it.
        unsafe {
            out_completion.write(OgmaCompletion {
                kind: COMPLETION_INTERRUPTED,
                reserved: EXECUTION_INTERRUPTION_CANCELLED,
                value: OgmaHandle::default(),
            })
        };
        return OgmaStatus::OK;
    }
    let (kind, number) = if input == 73.0 {
        (COMPLETION_THROW, -7.0)
    } else {
        (COMPLETION_NORMAL, input + 11.0)
    };
    let mut value = OgmaHandle::default();
    // SAFETY: allocate the callback result after collection.
    let status = unsafe { ogma_context_create_number(runtime, context, number, &mut value) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: caller provided writable completion storage.
    unsafe {
        out_completion.write(OgmaCompletion {
            kind,
            reserved: 0,
            value,
        })
    };
    OgmaStatus::OK
}

unsafe extern "C-unwind" fn native_transition_callback(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    arguments: *const OgmaHandle,
    arguments_len: usize,
    out_completion: *mut OgmaCompletion,
    user_data: *mut c_void,
) -> OgmaStatus {
    if runtime.is_null() || out_completion.is_null() || arguments.is_null() || user_data.is_null() {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // SAFETY: this callback is registered with a stable boxed state and the dispatcher
    // provides callback-scoped handles for the exact Core IR call-boundary signature.
    let state = unsafe { &*user_data.cast::<NativeTransitionCallbackState>() };
    let plan = &state.plan;
    let argument_offset = if plan.is_host_call {
        0
    } else if plan.is_construct {
        1
    } else {
        2
    };
    let expected_arguments = plan.arguments.len() + argument_offset;
    if arguments_len != expected_arguments {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    // SAFETY: the dispatcher supplies callback-scoped readable argument handles.
    let arguments = unsafe { std::slice::from_raw_parts(arguments, arguments_len) };
    let callee = if plan.is_host_call { OgmaHandle::default() } else { arguments[0] };
    // Native host.call has no callee/receiver inputs; construct uses its
    // constructor as newTarget; call carries an explicit receiver.
    let this_value = if plan.is_host_call {
        OgmaHandle::default()
    } else if plan.is_construct {
        callee
    } else {
        arguments[1]
    };
    let call_arguments = &arguments[argument_offset..];

    let mut roots = Vec::with_capacity(plan.entry.live_slots.len());
    for slot in &plan.entry.live_slots {
        let Some(root) = plan.root_slots.iter().find(|root| root.slot == *slot) else {
            return OgmaStatus::INVALID_COMPLETION;
        };
        let value = if !plan.is_host_call && root.value_id == plan.callee {
            callee
        } else if !plan.is_host_call && root.value_id == plan.this_value {
            this_value
        } else if let Some(index) = plan.arguments.iter().position(|id| id == &root.value_id) {
            call_arguments[index]
        } else {
            return OgmaStatus::INVALID_COMPLETION;
        };
        roots.push(OgmaNativeRootSlotV1 {
            slot: *slot,
            reserved: 0,
            value,
        });
    }
    let mut result_root = OgmaNativeRootSlotV1 {
        slot: plan.result_slot,
        reserved: 0,
        value: OgmaHandle::default(),
    };

    // Reject the wrong arity before frame entry or Runtime dispatch. If the
    // generated guard is missing, this non-callable receiver returns TYPE_MISMATCH.
    let mut rejected_frame = OgmaNativeFrameHandle::default();
    let mut rejected_completion = OgmaExecutionCompletionV1::default();
    let mut rejected_result_root = OgmaNativeRootSlotV1 {
        slot: plan.result_slot,
        reserved: 0,
        value: OgmaHandle::default(),
    };
    // For zero-argument profiles, subtracting one with saturation would still
    // pass the expected arity and accidentally exercise the success path. Supply
    // one already-rooted handle instead; the generated entry rejects the count
    // before reading this deliberately extra argument or entering a native frame.
    let unexpected_argument = this_value;
    let rejected_arguments = if call_arguments.is_empty() {
        ptr::addr_of!(unexpected_argument)
    } else {
        call_arguments.as_ptr()
    };
    let rejected_arguments_len =
        native_gc_codegen::invalid_probe_argument_count(plan.arguments.len());
    debug_assert_ne!(rejected_arguments_len as usize, plan.arguments.len());
    let rejected_status = unsafe {
        if plan.is_host_call {
            ogma_ogm66_native_host_call_probe(
                runtime.cast::<c_void>(), &context, &state.descriptor.descriptor,
                roots.as_mut_ptr(), &mut rejected_frame, rejected_arguments,
                rejected_arguments_len, &mut rejected_completion, &mut rejected_result_root,
            )
        } else if plan.is_construct {
            ogma_ogm66_native_construct_probe(
                runtime.cast::<c_void>(), &context, &state.descriptor.descriptor,
                roots.as_mut_ptr(), &mut rejected_frame, &callee, &this_value,
                rejected_arguments, rejected_arguments_len, &mut rejected_completion,
                &mut rejected_result_root,
            )
        } else {
            ogma_ogm66_native_call_probe(
                runtime.cast::<c_void>(), &context, &state.descriptor.descriptor,
                roots.as_mut_ptr(), &mut rejected_frame, &callee, &this_value,
                rejected_arguments, rejected_arguments_len, &mut rejected_completion,
                &mut rejected_result_root,
            )
        }
    };
    if rejected_status != OgmaStatus::INVALID_ARGUMENT
        || rejected_frame != OgmaNativeFrameHandle::default()
    {
        return OgmaStatus::INTERNAL_ERROR;
    }
    let mut frame = OgmaNativeFrameHandle::default();
    let mut nested = OgmaExecutionCompletionV1::default();
    // SAFETY: the plan-derived descriptor, exact entry roots, result-root record,
    // borrowed handles and completion storage outlive this synchronous native call.
    let status = unsafe {
        if plan.is_host_call {
            ogma_ogm66_native_host_call_probe(
                runtime.cast::<c_void>(), &context, &state.descriptor.descriptor,
                roots.as_mut_ptr(), &mut frame, call_arguments.as_ptr(),
                plan.arguments.len() as u64, &mut nested, &mut result_root,
            )
        } else if plan.is_construct {
            ogma_ogm66_native_construct_probe(
                runtime.cast::<c_void>(), &context, &state.descriptor.descriptor,
                roots.as_mut_ptr(), &mut frame, &callee, &this_value,
                call_arguments.as_ptr(), plan.arguments.len() as u64, &mut nested,
                &mut result_root,
            )
        } else {
            ogma_ogm66_native_call_probe(
                runtime.cast::<c_void>(), &context, &state.descriptor.descriptor,
                roots.as_mut_ptr(), &mut frame, &callee, &this_value,
                call_arguments.as_ptr(), plan.arguments.len() as u64, &mut nested,
                &mut result_root,
            )
        }
    };
    if status != OgmaStatus::OK {
        return status;
    }
    if nested.struct_size as usize != size_of::<OgmaExecutionCompletionV1>() || nested.reserved != 0
    {
        return OgmaStatus::INVALID_COMPLETION;
    }
    let kind = match nested.kind {
        EXECUTION_COMPLETION_RETURN => COMPLETION_NORMAL,
        EXECUTION_COMPLETION_THROW => COMPLETION_THROW,
        EXECUTION_COMPLETION_INTERRUPTED => {
            // ABI 1.8 forwards the nested interruption through the unchanged C
            // completion record; no placeholder Normal value may escape here.
            // The outer dispatcher validates the registered callback ABI minor.
            // SAFETY: out_completion is writable for this synchronous callback.
            unsafe {
                out_completion.write(OgmaCompletion {
                    kind: COMPLETION_INTERRUPTED,
                    reserved: nested.interruption,
                    value: OgmaHandle::default(),
                })
            };
            return OgmaStatus::OK;
        }
        _ => return OgmaStatus::INVALID_COMPLETION,
    };
    // The nested result is callback-rooted independently of the native frame.
    // SAFETY: the outer host dispatcher supplied writable completion storage.
    unsafe {
        out_completion.write(OgmaCompletion {
            kind,
            reserved: 0,
            value: nested.value,
        })
    };
    OgmaStatus::OK
}

fn validate_native_transition_metadata(
    descriptor: &NativeTransitionFrameDescriptor,
    plan: &NativeReentrantCallPlan,
) -> Result<()> {
    // Both backend objects export distinct immutable metadata records for
    // the call and construction ABI; their safepoint layout is versioned equally.
    // SAFETY: the matching generated entry is linked with its exact metadata symbol.
    let (metadata, metadata_len, expected_magic) = if plan.is_host_call {
        (std::ptr::addr_of!(ogma_ogm66_native_host_call_metadata).cast::<u8>(), 240, b"OGM66H01".as_slice())
    } else if plan.is_construct {
        (std::ptr::addr_of!(ogma_ogm66_native_construct_metadata).cast::<u8>(), 232, b"OGM66C01".as_slice())
    } else {
        (std::ptr::addr_of!(ogma_ogm66_native_call_metadata).cast::<u8>(), 232, b"OGM66R03".as_slice())
    };
    let bytes = unsafe { std::slice::from_raw_parts(metadata, metadata_len) };
    let read_u32 = |offset: usize| {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("metadata u32"))
    };
    let read_u64 = |offset: usize| {
        u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("metadata u64"))
    };
    ensure!(
        &bytes[..8] == expected_magic
    );
    ensure!(read_u32(8) == metadata_len as u32 && read_u32(12) == NATIVE_ROOT_PROTOCOL_VERSION);
    ensure!(read_u64(16) == plan.function_id);
    ensure!(read_u32(24) == plan.root_slot_count);
    ensure!(read_u32(28) == 5);
    if plan.is_host_call {
        let identity = u64::from_le_bytes(bytes[232..240].try_into().expect("host capability identity"));
        ensure!(Some(identity) == plan.capability_identity);
    }
    ensure!(descriptor.descriptor.struct_size as usize == size_of::<OgmaNativeFrameDescriptorV1>());
    ensure!(descriptor.descriptor.protocol_version == NATIVE_ROOT_PROTOCOL_VERSION);
    ensure!(descriptor.descriptor.function_id == plan.function_id);
    ensure!(descriptor.descriptor.root_slot_count == plan.root_slot_count);
    ensure!(descriptor.descriptor.safepoint_count as usize == plan.ordered_safepoints.len());
    ensure!(descriptor._maps.len() == plan.ordered_safepoints.len());
    ensure!(descriptor._live_slots.len() == plan.ordered_safepoints.len());
    for (index, expected) in plan.ordered_safepoints.iter().enumerate() {
        let offset = 32 + index * 40;
        let map = &descriptor._maps[index];
        ensure!(read_u32(offset) == expected.id);
        ensure!(read_u32(offset + 4) as usize == expected.live_slots.len());
        ensure!(map.struct_size as usize == size_of::<OgmaNativeSafepointMapV1>());
        ensure!(map.safepoint_id == expected.id && map.reserved == 0);
        ensure!(map.live_slot_count as usize == expected.live_slots.len());
        ensure!(map.live_slots == descriptor._live_slots[index].as_ptr());
        ensure!(descriptor._live_slots[index].as_ref() == expected.live_slots.as_slice());
        for slot_index in 0..8 {
            let expected_slot = expected
                .live_slots
                .get(slot_index)
                .copied()
                .unwrap_or(u32::MAX);
            ensure!(read_u32(offset + 8 + slot_index * 4) == expected_slot);
        }
    }
    Ok(())
}

fn lower_ogm66_host_call_plan() -> Result<NativeReentrantCallPlan> {
    let document = parse_and_verify(include_str!("../fixtures/ogm66-native-host-call.json"))
        .map_err(|diagnostics| anyhow::anyhow!("verify OGM-66 Core IR host.call fixture: {diagnostics:?}"))?;
    let function = match lower_function(&document)? {
        LoweringDecision::Native { function } => *function,
        LoweringDecision::PortableFallback { reasons } => anyhow::bail!(
            "OGM-66 host.call fixture did not lower to a native plan: {reasons:?}"
        ),
    };
    build_reentrant_host_call_codegen_plan(&function)
}

fn lower_ogm66_call_plan() -> Result<NativeReentrantCallPlan> {
    let document = parse_and_verify(include_str!("../fixtures/ogm66-native-js-call.json"))
        .map_err(|diagnostics| {
            anyhow::anyhow!("verify OGM-66 Core IR js.call fixture: {diagnostics:?}")
        })?;
    let function = match lower_function(&document)? {
        LoweringDecision::Native { function } => *function,
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!(
                "OGM-66 Core IR js.call fixture fell back instead of producing a native helper plan: {reasons:?}"
            )
        }
    };
    build_reentrant_call_codegen_plan(&function)
}

fn lower_ogm66_construct_plan() -> Result<NativeReentrantCallPlan> {
    let document = parse_and_verify(include_str!("../fixtures/ogm66-native-js-construct.json"))
        .map_err(|diagnostics| {
            anyhow::anyhow!("verify OGM-66 Core IR js.construct fixture: {diagnostics:?}")
        })?;
    let function = match lower_function(&document)? {
        LoweringDecision::Native { function } => *function,
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!(
                "OGM-66 Core IR js.construct fixture fell back instead of producing a native helper plan: {reasons:?}"
            )
        }
    };
    build_reentrant_construct_codegen_plan(&function)
}

fn compile_module(source_text: &str) -> Vec<Vec<u8>> {
    let allocator = Allocator::default();
    let source = SourceFile::new(
        "ogm65-native-gc-host",
        "memory:///ogm65-native-gc-host.js",
        None,
        source_text,
    )
    .expect("valid source");
    let parsed = parse(&allocator, &source, ParseRequestOptions::default()).expect("source parses");
    let compiled = compile_to_bytecode(&parsed).expect("source compiles and verifies to OGMB");
    compiled
        .functions
        .into_iter()
        .map(|function| function.artifact.bytes)
        .collect()
}

fn completion_returns_same_object(
    context: &mut ogma_embedding::Context<'_>,
    dispatch_module_id: LoadedModuleId,
    same_value_function_id: &str,
    completion: ExecutionCompletion,
    expected: Value,
) -> Result<bool> {
    let ExecutionCompletion::Return(actual) = completion else {
        return Ok(false);
    };
    let comparison = context
        .execute_in_module(
            dispatch_module_id,
            same_value_function_id,
            &[actual, expected],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("compare managed JavaScript object identity: {error:?}")
        })?;
    Ok(matches!(
        comparison.completion,
        ExecutionCompletion::Return(value) if value.as_boolean() == Some(true)
    ))
}

pub fn run(backend: &str, manifest_path: &Path) -> Result<()> {
    // The manifest is re-read and every object/OGMB digest and verifier result is
    // checked before the Runtime accepts either execution path.
    let manifest = validate_manifest_path(manifest_path).with_context(|| {
        format!(
            "validate OGM-68 hybrid manifest {}",
            manifest_path.display()
        )
    })?;
    ensure!(
        manifest.profile_mode == ProfileMode::HybridCandidate,
        "OGM-68 Runtime proof requires an explicit hybrid candidate profile"
    );
    let backend_matches = matches!(
        (backend, manifest.backend_candidate),
        (
            "cranelift",
            Some(ogma_hybrid_artifacts::BackendCandidate::Cranelift)
        ) | ("llvm", Some(ogma_hybrid_artifacts::BackendCandidate::Llvm))
    );
    ensure!(
        backend_matches,
        "linked backend {backend} does not match hybrid manifest candidate {:?}",
        manifest.backend_candidate
    );
    ensure!(
        manifest.target.triple == target_lexicon::HOST.to_string(),
        "hybrid manifest target {} does not match running host {}",
        manifest.target.triple,
        target_lexicon::HOST
    );
    ensure!(
        manifest.build.native_root_protocol_version == NATIVE_ROOT_PROTOCOL_VERSION,
        "hybrid manifest native root protocol does not match Runtime"
    );
    let abi = ogma_abi_version();
    let negotiated = ogma_embedding::negotiate_abi(
        manifest.runtime_abi.major,
        manifest.runtime_abi.minimum_minor,
        manifest.runtime_abi.feature_bits,
    )
    .map_err(|error| anyhow::anyhow!("hybrid manifest Runtime ABI is incompatible: {error:?}"))?;
    ensure!(negotiated.major == abi.major && negotiated.minor == abi.minor);
    let native_probe = manifest
        .functions
        .iter()
        .find(|item| {
            matches!(
                &item.primary_path,
                PrimaryExecutionPath::NativeAot { object_id, symbol, .. }
                    if object_id == "ogm65-native-gc" && symbol == OGM65_NATIVE_GC_ENTRY_SYMBOL
            )
        })
        .context("hybrid manifest does not select the linked OGM-65 native entry")?;
    ensure!(
        native_probe.fallback_policy == FallbackPolicy::PortableOnGuardFailure,
        "native OGM-65 entry must retain its portable guard-failure fallback"
    );
    let transition_object = manifest
        .native_objects
        .iter()
        .find(|item| item.id == "ogm66-native-transition")
        .context("hybrid manifest omits the linked OGM-66 transition object")?;
    ensure!(
        transition_object.relative_path == "ogma-native-interpreter-transition.o",
        "manifest OGM-66 transition object does not match the linked object path"
    );
    let transition_entry = manifest.native_module_entries.iter()
        .find(|item|
            item.module_id == "ogma:runtime.native-interpreter-transition"
                && item.export_name == "call"
                && item.object_id == "ogm66-native-transition"
                && item.symbol == "ogma_ogm66_native_call_probe"
        )
        .context("hybrid manifest does not bind OGM-66 native transition export to its linked entry point")?;
    ensure!(
        transition_entry.calling_convention == "C"
            && transition_entry.signature == "ogma.runtime.native-interpreter-transition.v1",
        "OGM-66 native transition entry ABI metadata is incompatible"
    );
    let construct_object = manifest
        .native_objects
        .iter()
        .find(|item| item.id == "ogm66-native-construct")
        .context("hybrid manifest omits the linked OGM-66 standard construct object")?;
    ensure!(
        construct_object.relative_path == "ogma-native-interpreter-construct.o",
        "manifest OGM-66 construct object does not match the linked object path"
    );
    let construct_entry = manifest
        .native_module_entries
        .iter()
        .find(|item| {
            item.module_id == "ogma:runtime.native-interpreter-transition"
                && item.export_name == "construct"
                && item.object_id == "ogm66-native-construct"
                && item.symbol == "ogma_ogm66_native_construct_probe"
        })
        .context("hybrid manifest does not bind OGM-66 standard construct export to its linked entry point")?;
    ensure!(
        construct_entry.calling_convention == "C"
            && construct_entry.signature == "ogma.runtime.native-interpreter-construct.v1",
        "OGM-66 native construct entry ABI metadata is incompatible"
    );
    let construct_module = manifest
        .module_graph
        .included_modules
        .iter()
        .find(|item| item.specifier == "ogma:runtime.native-interpreter-transition")
        .context("hybrid manifest omits the native interpreter-transition host module")?;
    ensure!(
        construct_module.exports.contains("construct"),
        "native interpreter-transition host module omits the construct export"
    );
    let host_call_object = manifest
        .native_objects
        .iter()
        .find(|item| item.id == "ogm66-native-host-call")
        .context("hybrid manifest omits the ABI 1.8 host-capability-call object")?;
    ensure!(
        host_call_object.relative_path == "ogma-native-host-call.o",
        "manifest OGM-66 host-call object does not match the linked object path"
    );
    let host_call_entry = manifest
        .native_module_entries
        .iter()
        .find(|item| {
            item.module_id == "ogma:runtime.native-host-capability-call"
                && item.export_name == "call"
                && item.object_id == "ogm66-native-host-call"
                && item.symbol == "ogma_ogm66_native_host_call_probe"
        })
        .context("manifest does not bind ABI 1.8 host-call export to its linked entry point")?;
    ensure!(
        host_call_entry.calling_convention == "C"
            && host_call_entry.signature == "ogma.runtime.native-host-capability-call.v1",
        "ABI 1.8 native host-call entry metadata is incompatible"
    );
    let host_call_module = manifest
        .module_graph
        .included_modules
        .iter()
        .find(|item| item.specifier == "ogma:runtime.native-host-capability-call")
        .context("hybrid manifest omits the ABI 1.8 native host-capability-call module")?;
    ensure!(
        host_call_module.exports.contains("call")
            && manifest
                .module_graph
                .roots
                .contains("ogma:runtime.native-host-capability-call")
            && manifest.module_graph.native_module_references.iter().any(|reference| {
                reference.specifier == "ogma:runtime.native-host-capability-call"
                    && reference.imported_names.contains("call")
            }),
        "ABI 1.8 native host-call module is not rooted and referenced by its call export"
    );
    let dynamic_fallback = manifest
        .functions
        .iter()
        .find(|item| item.function_name == "dynamicFallback")
        .context("hybrid manifest omits the dynamic fallback function")?;
    let dynamic_artifact_id = match &dynamic_fallback.primary_path {
        PrimaryExecutionPath::PortableInterpreter { artifact_id } => artifact_id,
        PrimaryExecutionPath::NativeAot { .. } => {
            anyhow::bail!("dynamicFallback must remain on the portable interpreter")
        }
    };
    ensure!(
        dynamic_fallback.fallback_policy == FallbackPolicy::PortableOnly
            && dynamic_fallback
                .selection_reason
                .contains("native.dynamic_add_fallback"),
        "dynamicFallback does not preserve the native lowerer's portable-fallback decision"
    );
    let dynamic_artifact = manifest
        .portable_artifacts
        .iter()
        .find(|item| &item.id == dynamic_artifact_id)
        .context("dynamicFallback OGMB artifact is missing from the manifest")?;
    ensure!(dynamic_artifact.function_id == dynamic_fallback.function_id);
    ensure!(abi.major == ABI_VERSION && abi.minor == ABI_MINOR);
    ensure!(
        abi.features & (1 << 5) != 0,
        "Runtime does not advertise native shadow-root support"
    );
    ensure!(
        abi.features & FEATURE_NATIVE_EXECUTION_POLLS != 0,
        "Runtime does not advertise shared native execution polling"
    );
    ensure!(
        abi.features & FEATURE_PROPERTY_READS != 0,
        "Runtime does not advertise callback-scoped static named-property reads"
    );
    ensure!(
        abi.features & FEATURE_PROPERTY_WRITES != 0,
        "Runtime does not advertise callback-scoped static named-property writes"
    );
    ensure!(
        abi.features & FEATURE_EXECUTION_CONSTRUCTS != 0,
        "Runtime does not advertise native-to-interpreter JavaScript construction"
    );
    ensure!(
        abi.features & ogma_embedding::FEATURE_HOST_CAPABILITY_CALLS != 0,
        "Runtime does not advertise ABI 1.8 native host-capability calls"
    );
    ensure!(
        abi.features & ogma_embedding::FEATURE_HOST_CAPABILITY_CALLS != 0,
        "Runtime does not advertise ABI 1.8 native host-capability calls"
    );
    let native_execution_function = lower_native_execution_loop_function()?;
    let native_execution_metadata = validate_linked_execution_metadata(&native_execution_function)?;
    let native_execution_frame_descriptor =
        RuntimeFrameDescriptor::new(&native_execution_function)?;
    ensure!(
        size_of::<NativeExecutionMetadataV1>() == 80
            && native_execution_metadata.safepoints.len() == 10,
        "OGM-67 metadata schema layout changed unexpectedly"
    );
    let native_execution_config = NativeExecutionCallbackConfig {
        descriptor: &native_execution_frame_descriptor.descriptor,
        measure_overhead: false,
    };
    let native_execution_measure_config = NativeExecutionCallbackConfig {
        descriptor: &native_execution_frame_descriptor.descriptor,
        measure_overhead: true,
    };
    let function = lower_native_gc_function()?;
    let metadata = validate_linked_metadata(&function)?;
    let descriptor = RuntimeFrameDescriptor::new(&function)?;
    let cfg_function = lower_native_gc_join_function()?;
    let cfg_metadata = validate_linked_cfg_metadata(&cfg_function)?;
    let _cfg_descriptor = RuntimeFrameDescriptor::new(&cfg_function)?;
    ensure!(
        size_of::<NativeGcMetadataV1>() == 152,
        "host/native allocation metadata layout changed unexpectedly"
    );
    ensure!(
        size_of::<NativeGcCfgMetadataV1>() == 272,
        "host/native CFG-join metadata layout changed unexpectedly"
    );

    let engine = Engine::new(EngineConfig {
        // Every generated Core IR operation and CFG edge is charged in a
        // separate one-unit poll, including the loop comparison and branch.
        interrupt_poll_interval: 1,
        ..EngineConfig::default()
    })
    .map_err(|error| anyhow::anyhow!("create Engine: {error:?}"))?;
    let mut runtime = engine
        .create_runtime()
        .map_err(|error| anyhow::anyhow!("create Runtime: {error:?}"))?;
    let mut context = runtime
        .create_context()
        .map_err(|error| anyhow::anyhow!("create Context: {error:?}"))?;

    // Load precisely the OGMB artifact selected by the validated manifest. This
    // executes a dynamic operation deliberately rejected by native lowering.
    let artifact_root = manifest_path
        .parent()
        .context("hybrid manifest has no artifact root")?;
    let native_fallback_artifact = manifest
        .portable_artifacts
        .iter()
        .find(|item| item.id == native_probe.portable_fallback_artifact_id)
        .context("native AOT function has no matching portable OGMB fallback")?;
    ensure!(native_fallback_artifact.function_id == native_probe.function_id);
    let native_fallback_path = artifact_root.join(&native_fallback_artifact.relative_path);
    let native_fallback_bytes = fs::read(&native_fallback_path).with_context(|| {
        format!(
            "read selected native-function fallback {}",
            native_fallback_path.display()
        )
    })?;
    ensure!(native_fallback_bytes.len() as u64 == native_fallback_artifact.size_bytes);
    ensure!(sha256_hex(&native_fallback_bytes) == native_fallback_artifact.sha256);
    let native_fallback_module_id = context
        .load_module_with_id([native_fallback_bytes])
        .map_err(|error| {
            anyhow::anyhow!("load selected native-function OGMB fallback: {error:?}")
        })?;
    let native_fallback_functions = context
        .functions_in_module(native_fallback_module_id)
        .map_err(|error| anyhow::anyhow!("enumerate native-function OGMB fallback: {error:?}"))?;
    let native_fallback_id = native_fallback_functions
        .iter()
        .find(|item| item.id == native_probe.function_id && item.name == native_probe.function_name)
        .context("native-function fallback is not the function selected by the manifest")?
        .id
        .clone();
    let native_fallback_report = context
        .execute_in_module(
            native_fallback_module_id,
            &native_fallback_id,
            &[],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute selected native-function OGMB fallback: {error:?}")
        })?;
    ensure!(
        matches!(native_fallback_report.completion, ExecutionCompletion::Return(value) if value.value_type() == ValueType::Object),
        "native-function portable fallback did not preserve its object result: {:?}",
        native_fallback_report.completion
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "native-function portable fallback left native frame roots active"
    );

    let mut dynamic_module_artifacts = Vec::new();
    let mut selected_dynamic_artifact_loaded = false;
    for artifact in manifest
        .portable_artifacts
        .iter()
        .filter(|item| item.module_id == dynamic_artifact.module_id)
    {
        let path = artifact_root.join(&artifact.relative_path);
        let bytes = fs::read(&path)
            .with_context(|| format!("read dynamic module OGMB {}", path.display()))?;
        ensure!(bytes.len() as u64 == artifact.size_bytes);
        ensure!(
            sha256_hex(&bytes) == artifact.sha256,
            "dynamic module OGMB {} failed its manifest digest",
            artifact.id
        );
        selected_dynamic_artifact_loaded |= artifact.id == *dynamic_artifact_id;
        dynamic_module_artifacts.push(bytes);
    }
    ensure!(
        selected_dynamic_artifact_loaded && dynamic_module_artifacts.len() >= 2,
        "dynamic fallback must be loaded with its complete module compilation unit and parent environment"
    );
    let dynamic_module_id = context
        .load_module_with_id(dynamic_module_artifacts)
        .map_err(|error| {
            anyhow::anyhow!("load manifest-selected dynamic fallback module OGMB unit: {error:?}")
        })?;
    let dynamic_functions = context
        .functions_in_module(dynamic_module_id)
        .map_err(|error| anyhow::anyhow!("enumerate dynamic fallback module OGMB: {error:?}"))?;
    let dynamic_function_id = dynamic_functions
        .iter()
        .find(|item| {
            item.id == dynamic_fallback.function_id && item.name == dynamic_fallback.function_name
        })
        .context("manifest-selected dynamic fallback function is absent from loaded OGMB module")?
        .id
        .clone();
    let string_left = context
        .create_string("value:")
        .map_err(|error| anyhow::anyhow!("create dynamic fallback String input: {error:?}"))?;
    let string_report = context
        .execute_in_module(
            dynamic_module_id,
            &dynamic_function_id,
            &[string_left, Value::number(42.0)],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute manifest-selected dynamic String fallback: {error:?}")
        })?;
    let string_result = match string_report.completion {
        ExecutionCompletion::Return(value) => value,
        completion => {
            anyhow::bail!("dynamic String fallback returned unexpected completion {completion:?}")
        }
    };
    ensure!(
        string_result.value_type() == ValueType::String,
        "dynamic String addition changed its ECMAScript result type"
    );
    let string_result = String::from_utf16(&context.read_string_utf16(string_result)?)
        .context("decode dynamic fallback String result")?;
    ensure!(
        string_result == "value:42",
        "dynamic portable fallback changed ECMAScript addition semantics: {string_result:?}"
    );

    let number_report = context
        .execute_in_module(
            dynamic_module_id,
            &dynamic_function_id,
            &[Value::number(19.0), Value::number(23.0)],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute manifest-selected dynamic numeric fallback: {error:?}")
        })?;
    ensure!(
        matches!(number_report.completion, ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)),
        "dynamic numeric fallback changed ECMAScript addition semantics: {:?}",
        number_report.completion
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "portable fallback left native frames or roots active"
    );

    // Function identifiers are module-local. Keep this token because the same
    // Context loads the OGM-66 transition module later; never resolve these
    // JS helper IDs through the mutable active-module selection.
    let js_dispatch_module_id = context
        .load_module_with_id(compile_module(
            "function run(callback) { var captured = {}; var nested = function() { return callback(captured); }; return nested(); } function runProperty(callback, object) { return callback(object); } function runPropertyWrite(callback, object, value) { return callback(object, value); } function sameValue(left, right) { return left === right; } function runExecution(callback, start, limit, step) { return callback(start, limit, step) + 1; }",
        ))
        .map_err(|error| anyhow::anyhow!("load JS callback dispatch module: {error:?}"))?;
    let functions = context
        .functions_in_module(js_dispatch_module_id)
        .map_err(|error| anyhow::anyhow!("enumerate JS entry points: {error:?}"))?;
    let function_id = functions
        .iter()
        .find(|function| function.name == "run")
        .ok_or_else(|| anyhow::anyhow!("missing run(callback) entry point"))?
        .id
        .clone();
    let run_property_id = functions
        .iter()
        .find(|function| function.name == "runProperty")
        .ok_or_else(|| anyhow::anyhow!("missing runProperty(callback,object) entry point"))?
        .id
        .clone();
    let run_property_write_id = functions
        .iter()
        .find(|function| function.name == "runPropertyWrite")
        .ok_or_else(|| {
            anyhow::anyhow!("missing runPropertyWrite(callback,object,value) entry point")
        })?
        .id
        .clone();
    let same_value_function_id = functions
        .iter()
        .find(|function| function.name == "sameValue")
        .ok_or_else(|| anyhow::anyhow!("missing sameValue(left,right) identity assertion helper"))?
        .id
        .clone();
    let run_execution_id = functions
        .iter()
        .find(|function| function.name == "runExecution")
        .ok_or_else(|| {
            anyhow::anyhow!("missing runExecution(callback,start,limit,step) entry point")
        })?
        .id
        .clone();

    let normal_descriptor = host_descriptor(0x6502, b"native.gc.probe", ptr::null_mut());
    let failure_descriptor = host_descriptor(
        0x6503,
        b"native.gc.error",
        ptr::addr_of!(FAIL_MODE).cast_mut().cast::<c_void>(),
    );
    let panic_descriptor = host_descriptor(
        0x6504,
        b"native.gc.panic",
        ptr::addr_of!(PANIC_MODE).cast_mut().cast::<c_void>(),
    );
    let transport_error_descriptor = host_descriptor(
        0x6505,
        b"native.gc.transport-error",
        ptr::addr_of!(CALLBACK_ERROR_MODE)
            .cast_mut()
            .cast::<c_void>(),
    );
    let cfg_left_descriptor = host_descriptor(
        0x6506,
        b"native.gc.cfg-left",
        ptr::addr_of!(CFG_LEFT_MODE).cast_mut().cast::<c_void>(),
    );
    let cfg_right_descriptor = host_descriptor(
        0x6507,
        b"native.gc.cfg-right",
        ptr::addr_of!(CFG_RIGHT_MODE).cast_mut().cast::<c_void>(),
    );
    let property_read_descriptor = host_descriptor(
        0x6508,
        b"native.gc.property-read",
        ptr::addr_of!(PROPERTY_READ_MODE)
            .cast_mut()
            .cast::<c_void>(),
    );
    let mut property_write_descriptor = host_descriptor(
        0x6509,
        b"native.gc.property-write",
        ptr::addr_of!(PROPERTY_WRITE_MODE)
            .cast_mut()
            .cast::<c_void>(),
    );
    property_write_descriptor.generic_callback = Some(native_property_write_callback);
    let mut native_execution_descriptor = host_descriptor(
        0x6701,
        b"native.execution.poll",
        ptr::addr_of!(native_execution_config)
            .cast_mut()
            .cast::<c_void>(),
    );
    native_execution_descriptor.generic_callback = Some(native_execution_callback);
    let mut native_execution_measure_descriptor = host_descriptor(
        0x6702,
        b"native.execution.measure",
        ptr::addr_of!(native_execution_measure_config)
            .cast_mut()
            .cast::<c_void>(),
    );
    native_execution_measure_descriptor.generic_callback = Some(native_execution_callback);
    // SAFETY: descriptors and callback/user_data storage remain valid until Context is dropped.
    let normal_slot = unsafe { context.register_c_host_function(&normal_descriptor) }
        .map_err(|error| anyhow::anyhow!("register linked native GC callback: {error:?}"))?;
    // SAFETY: static mode markers remain valid for the entire Context lifetime.
    let failure_slot = unsafe { context.register_c_host_function(&failure_descriptor) }
        .map_err(|error| anyhow::anyhow!("register early-error callback: {error:?}"))?;
    // SAFETY: static mode markers remain valid for the entire Context lifetime.
    let panic_slot = unsafe { context.register_c_host_function(&panic_descriptor) }
        .map_err(|error| anyhow::anyhow!("register unwind callback: {error:?}"))?;
    // SAFETY: static mode markers remain valid for the entire Context lifetime.
    let transport_error_slot =
        unsafe { context.register_c_host_function(&transport_error_descriptor) }
            .map_err(|error| anyhow::anyhow!("register transport-error callback: {error:?}"))?;
    // SAFETY: CFG branch mode markers remain valid for the complete Context lifetime.
    let cfg_left_slot = unsafe { context.register_c_host_function(&cfg_left_descriptor) }
        .map_err(|error| anyhow::anyhow!("register CFG-left callback: {error:?}"))?;
    // SAFETY: CFG branch mode markers remain valid for the complete Context lifetime.
    let cfg_right_slot = unsafe { context.register_c_host_function(&cfg_right_descriptor) }
        .map_err(|error| anyhow::anyhow!("register CFG-right callback: {error:?}"))?;
    let property_read_slot = unsafe { context.register_c_host_function(&property_read_descriptor) }
        .map_err(|error| anyhow::anyhow!("register native property-read callback: {error:?}"))?;
    let property_write_slot =
        unsafe { context.register_c_host_function(&property_write_descriptor) }.map_err(
            |error| anyhow::anyhow!("register native property-write callback: {error:?}"),
        )?;
    let native_execution_slot =
        unsafe { context.register_c_host_function(&native_execution_descriptor) }.map_err(
            |error| anyhow::anyhow!("register OGM-67 native execution callback: {error:?}"),
        )?;
    let native_execution_measure_slot =
        unsafe { context.register_c_host_function(&native_execution_measure_descriptor) }
            .map_err(|error| anyhow::anyhow!("register OGM-67 measurement callback: {error:?}"))?;
    let normal_function = context
        .create_host_function(normal_slot)
        .map_err(|error| anyhow::anyhow!("create normal callback handle: {error:?}"))?;
    let failure_function = context
        .create_host_function(failure_slot)
        .map_err(|error| anyhow::anyhow!("create failure callback handle: {error:?}"))?;
    let panic_function = context
        .create_host_function(panic_slot)
        .map_err(|error| anyhow::anyhow!("create panic callback handle: {error:?}"))?;
    let transport_error_function = context
        .create_host_function(transport_error_slot)
        .map_err(|error| anyhow::anyhow!("create transport-error callback handle: {error:?}"))?;
    let cfg_left_function = context
        .create_host_function(cfg_left_slot)
        .map_err(|error| anyhow::anyhow!("create CFG-left callback handle: {error:?}"))?;
    let cfg_right_function = context
        .create_host_function(cfg_right_slot)
        .map_err(|error| anyhow::anyhow!("create CFG-right callback handle: {error:?}"))?;
    let property_read_function =
        context
            .create_host_function(property_read_slot)
            .map_err(|error| {
                anyhow::anyhow!("create native property-read callback handle: {error:?}")
            })?;
    let property_write_function =
        context
            .create_host_function(property_write_slot)
            .map_err(|error| {
                anyhow::anyhow!("create native property-write callback handle: {error:?}")
            })?;
    let native_execution_function_handle = context
        .create_host_function(native_execution_slot)
        .map_err(|error| anyhow::anyhow!("create OGM-67 native execution Function: {error:?}"))?;
    let native_execution_measure_handle = context
        .create_host_function(native_execution_measure_slot)
        .map_err(|error| anyhow::anyhow!("create OGM-67 measurement Function: {error:?}"))?;

    // Compare the same canonical Core IR named-property function on the
    // portable OGMB interpreter and the linked native object, using one object
    // instance and one Runtime. The object remains persistently rooted across
    // the two executions so only the execution path changes.
    let property_document = parse_and_verify(include_str!(
        "../fixtures/ogm65-native-gc-property-read.json"
    ))
    .map_err(|diagnostics| {
        anyhow::anyhow!("verify portable named-property Core IR fixture: {diagnostics:?}")
    })?;
    let property_portable =
        ogma_compiler::bytecode::compile_function(&property_document).map_err(|diagnostics| {
            anyhow::anyhow!("compile portable named-property fixture: {diagnostics:?}")
        })?;
    let property_portable_module = context
        .load_module_with_id([property_portable.artifact.bytes])
        .map_err(|error| anyhow::anyhow!("load portable named-property OGMB: {error:?}"))?;
    let property_portable_id = context
        .functions_in_module(property_portable_module)
        .map_err(|error| anyhow::anyhow!("enumerate portable named-property OGMB: {error:?}"))?
        .into_iter()
        .find(|function| function.name == "native_gc_static_property_read")
        .context("portable named-property function is absent from its OGMB artifact")?
        .id;
    let property_object = context
        .create_object()
        .map_err(|error| anyhow::anyhow!("create property-read test receiver: {error:?}"))?;
    let property_object_root = context
        .persist(property_object)
        .map_err(|error| anyhow::anyhow!("persist property-read test receiver: {error:?}"))?;
    let property_object = context
        .resolve(property_object_root)
        .map_err(|error| anyhow::anyhow!("resolve property-read test receiver: {error:?}"))?;
    context
        .define_own_data_property(property_object, "score", Value::number(42.0))
        .map_err(|error| anyhow::anyhow!("define property-read test data property: {error:?}"))?;

    let portable_property_report = context
        .execute_in_module(
            property_portable_module,
            &property_portable_id,
            &[property_object],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute portable named-property read: {error:?}"))?;
    ensure!(
        matches!(
            portable_property_report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ),
        "portable named-property read did not return the own data property: {:?}",
        portable_property_report.completion
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "portable property-read comparison unexpectedly left native frame roots"
    );

    let property_callback = context
        .resolve(property_read_function)
        .map_err(|error| anyhow::anyhow!("resolve native property-read callback: {error:?}"))?;
    let property_baseline = context.heap_stats();
    let native_property_report = context
        .execute_in_module(
            js_dispatch_module_id,
            &run_property_id,
            &[property_callback, property_object],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute linked native property read: {error:?}"))?;
    ensure!(
        matches!(
            native_property_report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ),
        "native named-property read differs from the portable OGMB result: {:?}",
        native_property_report.completion
    );
    let property_after = context.heap_stats();
    ensure!(
        property_after.collections >= property_baseline.collections + 3,
        "native property read did not collect before/after the Runtime helper"
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "native property-read return leaked its GC frame or shadow roots"
    );
    // Compile and execute the same Core IR setter through the portable OGMB
    // interpreter and each linked native candidate. Use managed object values
    // so both receiver and assigned-value shadow roots are required across GC.
    let property_write_document = parse_and_verify(include_str!(
        "../fixtures/ogm65-native-gc-property-write.json"
    ))
    .map_err(|diagnostics| {
        anyhow::anyhow!("verify property-write Core IR fixture: {diagnostics:?}")
    })?;
    let property_write_portable = ogma_compiler::bytecode::compile_function(
        &property_write_document,
    )
    .map_err(|diagnostics| {
        anyhow::anyhow!("compile portable property-write fixture: {diagnostics:?}")
    })?;
    let property_write_module = context
        .load_module_with_id([property_write_portable.artifact.bytes])
        .map_err(|error| anyhow::anyhow!("load portable property-write OGMB: {error:?}"))?;
    let property_write_id = context
        .functions_in_module(property_write_module)
        .map_err(|error| anyhow::anyhow!("enumerate property-write OGMB: {error:?}"))?
        .into_iter()
        .find(|function| function.name == "native_gc_static_property_write")
        .context("portable property-write function is absent from its OGMB artifact")?
        .id;

    let portable_write_receiver = context
        .create_object()
        .map_err(|error| anyhow::anyhow!("create portable setter receiver: {error:?}"))?;
    let portable_write_receiver_root = context
        .persist(portable_write_receiver)
        .map_err(|error| anyhow::anyhow!("persist portable setter receiver: {error:?}"))?;
    let portable_write_receiver = context
        .resolve(portable_write_receiver_root)
        .map_err(|error| anyhow::anyhow!("resolve portable setter receiver: {error:?}"))?;
    context
        .define_own_data_property(portable_write_receiver, "score", Value::number(42.0))
        .map_err(|error| anyhow::anyhow!("initialize portable setter property: {error:?}"))?;
    let portable_assigned = context
        .create_object()
        .map_err(|error| anyhow::anyhow!("create portable assigned object: {error:?}"))?;
    let portable_write_report = context
        .execute_in_module(
            property_write_module,
            &property_write_id,
            &[portable_write_receiver, portable_assigned],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute portable named-property write: {error:?}"))?;
    ensure!(
        completion_returns_same_object(
            &mut context,
            js_dispatch_module_id,
            &same_value_function_id,
            portable_write_report.completion,
            portable_assigned,
        )?,
        "portable property assignment did not return the same managed JavaScript object"
    );
    let portable_read_after_write = context
        .execute_in_module(
            property_portable_module,
            &property_portable_id,
            &[portable_write_receiver],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("read portable property after write: {error:?}"))?;
    ensure!(
        completion_returns_same_object(
            &mut context,
            js_dispatch_module_id,
            &same_value_function_id,
            portable_read_after_write.completion,
            portable_assigned,
        )?,
        "portable property assignment did not update the own property"
    );

    let native_write_receiver = context
        .create_object()
        .map_err(|error| anyhow::anyhow!("create native setter receiver: {error:?}"))?;
    let native_write_receiver_root = context
        .persist(native_write_receiver)
        .map_err(|error| anyhow::anyhow!("persist native setter receiver: {error:?}"))?;
    let native_write_receiver = context
        .resolve(native_write_receiver_root)
        .map_err(|error| anyhow::anyhow!("resolve native setter receiver: {error:?}"))?;
    context
        .define_own_data_property(native_write_receiver, "score", Value::number(42.0))
        .map_err(|error| anyhow::anyhow!("initialize native setter property: {error:?}"))?;
    let native_assigned = context
        .create_object()
        .map_err(|error| anyhow::anyhow!("create native assigned object: {error:?}"))?;
    let property_write_callback = context
        .resolve(property_write_function)
        .map_err(|error| anyhow::anyhow!("resolve native property-write callback: {error:?}"))?;
    let property_write_baseline = context.heap_stats();
    let native_write_report = context
        .execute_in_module(
            js_dispatch_module_id,
            &run_property_write_id,
            &[
                property_write_callback,
                native_write_receiver,
                native_assigned,
            ],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute linked native property write: {error:?}"))?;
    ensure!(
        completion_returns_same_object(
            &mut context,
            js_dispatch_module_id,
            &same_value_function_id,
            native_write_report.completion,
            native_assigned,
        )?,
        "native property assignment did not return the same managed JavaScript object"
    );
    let native_read_after_write = context
        .execute_in_module(
            property_portable_module,
            &property_portable_id,
            &[native_write_receiver],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("read property after native write: {error:?}"))?;
    ensure!(
        completion_returns_same_object(
            &mut context,
            js_dispatch_module_id,
            &same_value_function_id,
            native_read_after_write.completion,
            native_assigned,
        )?,
        "native property assignment did not publish the assigned object into the shared Runtime"
    );
    let property_write_after = context.heap_stats();
    ensure!(
        property_write_after.collections >= property_write_baseline.collections + 3,
        "native property write did not collect before, after and at the return safepoint"
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "native property-write return leaked its GC frame or shadow roots"
    );
    context
        .release(portable_write_receiver_root)
        .map_err(|error| anyhow::anyhow!("release portable setter receiver root: {error:?}"))?;
    context
        .release(native_write_receiver_root)
        .map_err(|error| anyhow::anyhow!("release native setter receiver root: {error:?}"))?;

    context
        .release(property_object_root)
        .map_err(|error| anyhow::anyhow!("release property-read test receiver root: {error:?}"))?;

    let baseline = context.heap_stats();
    let callback = context
        .resolve(normal_function)
        .map_err(|error| anyhow::anyhow!("resolve normal callback: {error:?}"))?;
    let report = context
        .execute_in_module(
            js_dispatch_module_id,
            &function_id,
            &[callback],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!(
                "execute linked native code through the production interpreter: {error:?}"
            )
        })?;
    ensure!(
        matches!(report.completion, ExecutionCompletion::Return(value) if value.value_type() == ValueType::Object),
        "native Core IR allocation callback did not return a managed object: {:?}",
        report.completion
    );
    let after_normal = context.heap_stats();
    ensure!(
        after_normal.collections >= baseline.collections + 4,
        "generated native code did not force collection at all four declared safepoints"
    );
    ensure!(
        after_normal.reclaimed_objects > baseline.reclaimed_objects,
        "unrooted garbage was not reclaimed at a native safepoint"
    );
    let roots = context.root_snapshot();
    ensure!(roots.native_frames == 0 && roots.native_frame_roots == 0);
    ensure!(context.native_frame_snapshots().is_empty());

    let mut cfg_baseline = after_normal;
    for (callback_handle, branch_label) in
        [(cfg_left_function, "left"), (cfg_right_function, "right")]
    {
        let callback = context
            .resolve(callback_handle)
            .map_err(|error| anyhow::anyhow!("resolve CFG-{branch_label} callback: {error:?}"))?;
        let report = context
            .execute_in_module(
                js_dispatch_module_id,
                &function_id,
                &[callback],
                ExecutionRequest::default(),
            )
            .map_err(|error| {
                anyhow::anyhow!("execute linked native CFG-{branch_label} callback: {error:?}")
            })?;
        ensure!(
            matches!(report.completion, ExecutionCompletion::Return(value) if value.value_type() == ValueType::Object),
            "native CFG-{branch_label} path did not return the managed input object: {:?}",
            report.completion
        );
        let after_cfg = context.heap_stats();
        ensure!(
            after_cfg.collections >= cfg_baseline.collections + 7,
            "generated native CFG-{branch_label} path did not collect at each of its seven safepoints"
        );
        let roots = context.root_snapshot();
        ensure!(roots.native_frames == 0 && roots.native_frame_roots == 0);
        ensure!(context.native_frame_snapshots().is_empty());
        cfg_baseline = after_cfg;
    }

    let failure = context
        .resolve(failure_function)
        .map_err(|error| anyhow::anyhow!("resolve failure callback: {error:?}"))?;
    let failed = context
        .execute_in_module(
            js_dispatch_module_id,
            &function_id,
            &[failure],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute callback that exits with a registered native frame: {error:?}")
        })?;
    ensure!(matches!(failed.completion, ExecutionCompletion::Throw(_)));
    let roots = context.root_snapshot();
    ensure!(roots.native_frames == 0 && roots.native_frame_roots == 0);
    ensure!(context.native_frame_snapshots().is_empty());
    context
        .collect()
        .map_err(|error| anyhow::anyhow!("collect after callback error cleanup: {error:?}"))?;

    let transport_error = context
        .resolve(transport_error_function)
        .map_err(|error| anyhow::anyhow!("resolve transport-error callback: {error:?}"))?;
    let transport_error_result = context.execute_in_module(
        js_dispatch_module_id,
        &function_id,
        &[transport_error],
        ExecutionRequest::default(),
    );
    ensure!(
        matches!(
            transport_error_result,
            Err(ogma_embedding::ContextError::Interpreter(
                ogma_embedding::InterpreterError::HostCallbackFailed
            ))
        ),
        "non-OK C callback status must become HostCallbackFailed, got {transport_error_result:?}"
    );
    let roots = context.root_snapshot();
    ensure!(roots.native_frames == 0 && roots.native_frame_roots == 0);
    ensure!(context.native_frame_snapshots().is_empty());
    context.collect().map_err(|error| {
        anyhow::anyhow!("collect after callback transport-error cleanup: {error:?}")
    })?;

    let panic = context
        .resolve(panic_function)
        .map_err(|error| anyhow::anyhow!("resolve panic callback: {error:?}"))?;
    let panic_result = context.execute_in_module(
        js_dispatch_module_id,
        &function_id,
        &[panic],
        ExecutionRequest::default(),
    );
    ensure!(
        matches!(
            panic_result,
            Err(ogma_embedding::ContextError::Interpreter(
                ogma_embedding::InterpreterError::HostCallbackPanicked
            ))
        ),
        "C-unwind panic must be contained and returned as HostCallbackPanicked, got {panic_result:?}"
    );
    let roots = context.root_snapshot();
    ensure!(roots.native_frames == 0 && roots.native_frame_roots == 0);
    ensure!(context.native_frame_snapshots().is_empty());
    context
        .collect()
        .map_err(|error| anyhow::anyhow!("collect after callback unwind cleanup: {error:?}"))?;

    // Rebuild the exact native call plan from the same canonical Core IR fixture
    // consumed by both object backends, then validate the emitted object metadata
    // against its function identity, SSA-to-root slots and all five safepoints.
    let transition_plan = lower_ogm66_call_plan()?;
    let transition_state = Box::new(NativeTransitionCallbackState::new(transition_plan));
    validate_native_transition_metadata(&transition_state.descriptor, &transition_state.plan)?;
    let construct_plan = lower_ogm66_construct_plan()?;
    let construct_state = Box::new(NativeTransitionCallbackState::new(construct_plan));
    validate_native_transition_metadata(&construct_state.descriptor, &construct_state.plan)?;
    let host_call_plan = lower_ogm66_host_call_plan()?;
    let host_call_state = Box::new(NativeTransitionCallbackState::new(host_call_plan));
    validate_native_transition_metadata(&host_call_state.descriptor, &host_call_state.plan)?;
    let transition_abi = ogma_abi_version();
    ensure!(transition_abi.major == ABI_VERSION && transition_abi.minor >= 8);
    ensure!(size_of::<OgmaExecutionCompletionV1>() == 56);
    ensure!(
        host_call_state.plan.capability_identity
            == Some(ogma_embedding::stable_host_capability_identity("native.host.echo"))
    );

    // OGM-66 owns a separate function-ID namespace as well.
    let transition_source = OGM66_TRANSITION_SOURCE;
    let rust_reentry_function_offset = transition_source
        .find("function(value) { return value + 2; }")
        .context("nested native Rust re-entry leaf source span is missing")?;
    let rust_reentry_function_name = format!("<function@{rust_reentry_function_offset}>");
    let transition_module_id = context
        .load_module_with_id(compile_module(transition_source))
        .map_err(|error| anyhow::anyhow!("load OGM-66 native transition module: {error:?}"))?;
    let transition_functions = context
        .functions_in_module(transition_module_id)
        .map_err(|error| anyhow::anyhow!("enumerate OGM-66 functions: {error:?}"))?;
    let host_call_module_id = context
        .load_module_with_id(compile_module(OGM66_HOST_CALL_SOURCE))
        .map_err(|error| anyhow::anyhow!("load OGM-66 native host-call consumer: {error:?}"))?;
    let host_call_functions = context
        .functions_in_module(host_call_module_id)
        .map_err(|error| anyhow::anyhow!("enumerate OGM-66 host-call consumer: {error:?}"))?;
    let run_native_host_call = host_call_functions
        .iter()
        .find(|function| function.name == "runOgm66NativeHostCall")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66NativeHostCall consumer"))?
        .id
        .clone();
    ensure!(
        transition_functions
            .iter()
            .any(|function| function.id == run_execution_id),
        "OGM-67 module-local function-ID collision regression fixture is no longer exercised: {run_execution_id}"
    );

    let run_native_construct = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66NativeConstruct")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66NativeConstruct function"))?
        .id
        .clone();
    let run_native_construct_primitive = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66NativeConstructPrimitive")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66NativeConstructPrimitive function"))?
        .id
        .clone();
    let run_native_construct_object = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66NativeConstructObject")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66NativeConstructObject function"))?
        .id
        .clone();
    let run_native_construct_throw = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66NativeConstructThrow")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66NativeConstructThrow function"))?
        .id
        .clone();
    let run_native_construct_non_constructor = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66NativeConstructNonConstructor")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66NativeConstructNonConstructor function"))?
        .id
        .clone();

    let run_transition = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66NativeBridge")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66NativeBridge function"))?
        .id
        .clone();
    let run_transition_primitive = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66PrimitiveBridge")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66PrimitiveBridge function"))?
        .id
        .clone();
    let run_transition_managed = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66ManagedBridge")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66ManagedBridge function"))?
        .id
        .clone();
    let run_transition_throw = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66ThrowBridge")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66ThrowBridge function"))?
        .id
        .clone();
    let run_transition_cancel = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66CancelBridge")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66CancelBridge function"))?
        .id
        .clone();

    let run_transition_fuel = transition_functions
        .iter()
        .find(|function| function.name == "runOgm66FuelBridge")
        .ok_or_else(|| anyhow::anyhow!("missing runOgm66FuelBridge function"))?
        .id
        .clone();

    let rust_reentry_function_id = transition_functions
        .iter()
        .find(|function| function.name == rust_reentry_function_name)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "nested native Rust re-entry function is missing at {rust_reentry_function_name}"
            )
        })?
        .id
        .clone();
    // NativeF64FunctionDescriptor currently keys the VM fast path by Core IR
    // function ID. Reject any collision with an already loaded module rather
    // than allowing the proof callback to intercept an unrelated function.
    for (module_name, module_id) in [
        ("native fallback", native_fallback_module_id),
        ("dynamic fallback", dynamic_module_id),
        ("JS dispatch", js_dispatch_module_id),
        ("portable property", property_portable_module),
    ] {
        let existing_functions = context.functions_in_module(module_id).map_err(|error| {
            anyhow::anyhow!("enumerate {module_name} function identities: {error:?}")
        })?;
        ensure!(
            existing_functions
                .iter()
                .all(|function| function.id != rust_reentry_function_id),
            "reentrant native function ID {:?} collides with a function in the {module_name} module",
            rust_reentry_function_id
        );
    }
    let rust_reentry_factory_id = transition_functions
        .iter()
        .find(|function| function.name == "rustReentryFactory")
        .context("nested Rust re-entry factory is missing")?
        .id
        .clone();
    let reentry_factory_report = context
        .execute_in_module(
            transition_module_id,
            &rust_reentry_factory_id,
            &[],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("create OGM-66 reentrant function value: {error:?}"))?;
    let rust_reentry_function = match reentry_factory_report.completion {
        ExecutionCompletion::Return(value) if value.value_type() == ValueType::Function => value,
        completion => {
            anyhow::bail!("OGM-66 reentry factory did not return a Function: {completion:?}")
        }
    };
    let rust_reentry_handle = context
        .persist(rust_reentry_function)
        .map_err(|error| anyhow::anyhow!("root reentrant native Function: {error:?}"))?;
    let rust_reentry_value = context
        .resolve(rust_reentry_handle)
        .map_err(|error| anyhow::anyhow!("resolve reentrant native Function: {error:?}"))?;

    let reentry_native_dispatches = Arc::new(AtomicU64::new(0));
    let reentry_dispatch_counter = Arc::clone(&reentry_native_dispatches);
    context
        .register_native_f64_function(
            NativeF64FunctionDescriptor::new(rust_reentry_function_id, "rustReentryLeaf", 1, 1),
            move |arguments| {
                reentry_dispatch_counter.fetch_add(1, Ordering::Relaxed);
                arguments[0] + 2.0
            },
        )
        .map_err(|error| anyhow::anyhow!("register OGM-66 reentrant native F64 leaf: {error:?}"))?;

    let inner_slot = context
        .register_host_function(
            HostFunctionDescriptor::new(0x6603, "native.rust.inner-service")
                .with_effects(EFFECT_MAY_REENTER),
            move |call, _arguments| {
                let root = call
                    .retain_value(rust_reentry_value)
                    .map_err(HostError::Runtime)?;
                let callee = call.resolve_root(root).map_err(HostError::Runtime)?;
                let execution = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    call.call_function(callee, Value::undefined(), &[Value::number(1.0)])
                }));
                let cleanup = call.release_root(root);
                let completion = match execution {
                    Ok(result) => result.map_err(|_| HostError::CallbackFailed)?,
                    Err(payload) => {
                        let _ = cleanup;
                        std::panic::resume_unwind(payload)
                    }
                };
                cleanup.map_err(HostError::Runtime)?;
                Ok(match completion {
                    ExecutionCompletion::Return(value) => HostCallCompletion::Normal(value),
                    ExecutionCompletion::Throw(value) => HostCallCompletion::Throw(value),
                    ExecutionCompletion::Interrupted(reason) => {
                        HostCallCompletion::Interrupted(reason)
                    }
                })
            },
        )
        .map_err(|error| anyhow::anyhow!("register nested reentrant Rust service: {error:?}"))?;
    let inner_bridge = context
        .create_host_function(inner_slot)
        .map_err(|error| anyhow::anyhow!("create nested Rust service Function: {error:?}"))?;
    let inner_value = context
        .resolve(inner_bridge)
        .map_err(|error| anyhow::anyhow!("resolve nested Rust service Function: {error:?}"))?;
    let global = context
        .global_this()
        .map_err(|error| anyhow::anyhow!("resolve globalThis for OGM-66: {error:?}"))?;
    context
        .define_own_data_property(global, "innerBridge", inner_value)
        .map_err(|error| anyhow::anyhow!("install nested Rust service: {error:?}"))?;

    let cancellation = CancellationToken::new();
    let inner_cancellation = cancellation.clone();
    let cancel_slot = context
        .register_host_function(
            HostFunctionDescriptor::new(0x6604, "native.rust.cancel-service"),
            move |_call, _arguments| {
                inner_cancellation.cancel();
                Ok(HostCallCompletion::Normal(Value::undefined()))
            },
        )
        .map_err(|error| anyhow::anyhow!("register nested cancellation service: {error:?}"))?;
    let cancel_bridge = context
        .create_host_function(cancel_slot)
        .map_err(|error| anyhow::anyhow!("create nested cancellation Function: {error:?}"))?;
    let cancel_value = context
        .resolve(cancel_bridge)
        .map_err(|error| anyhow::anyhow!("resolve nested cancellation Function: {error:?}"))?;
    context
        .define_own_data_property(global, "cancelInner", cancel_value)
        .map_err(|error| anyhow::anyhow!("install nested cancellation service: {error:?}"))?;

    let mut construct_collect_descriptor = host_descriptor(
        0x6606,
        b"native.gc.collect-during-construct",
        ptr::null_mut(),
    );
    construct_collect_descriptor.effects |= EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC;
    construct_collect_descriptor.generic_callback = Some(native_construct_collect_callback);
    // SAFETY: this callback does not retain user_data and is valid for the Context lifetime.
    let construct_collect_slot =
        unsafe { context.register_c_host_function(&construct_collect_descriptor) }
            .map_err(|error| anyhow::anyhow!("register construct GC callback: {error:?}"))?;
    let construct_collect_function = context
        .create_host_function(construct_collect_slot)
        .map_err(|error| anyhow::anyhow!("create construct GC Function: {error:?}"))?;
    let construct_collect_value = context
        .resolve(construct_collect_function)
        .map_err(|error| anyhow::anyhow!("resolve construct GC Function: {error:?}"))?;
    context
        .define_own_data_property(global, "collectDuringConstruct", construct_collect_value)
        .map_err(|error| anyhow::anyhow!("install construct GC callback: {error:?}"))?;

    let mut native_host_call_echo_descriptor = host_descriptor(
        0x6610,
        b"native.host.echo",
        ptr::null_mut(),
    );
    native_host_call_echo_descriptor.effects |=
        EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
    native_host_call_echo_descriptor.generic_callback = Some(native_host_call_echo_callback);
    // SAFETY: the echo callback is static and retains no user_data.
    let native_host_call_echo_slot = unsafe {
        context.register_c_host_function(&native_host_call_echo_descriptor)
    }
    .map_err(|error| anyhow::anyhow!("register ABI 1.8 inner capability: {error:?}"))?;

    let transition_state_ptr = (&*transition_state as *const NativeTransitionCallbackState)
        .cast_mut()
        .cast::<c_void>();
    let mut native_bridge_descriptor = host_descriptor(
        0x6602,
        b"native.aot.interpreter-bridge",
        transition_state_ptr,
    );
    native_bridge_descriptor.effects |= EFFECT_MAY_REENTER;
    native_bridge_descriptor.generic_callback = Some(native_transition_callback);
    // SAFETY: the boxed callback state remains alive and stable until after the callback is unregistered.
    let native_bridge_slot = unsafe { context.register_c_host_function(&native_bridge_descriptor) }
        .map_err(|error| anyhow::anyhow!("register generated native bridge: {error:?}"))?;
    let native_bridge = context
        .create_host_function(native_bridge_slot)
        .map_err(|error| anyhow::anyhow!("create generated native bridge Function: {error:?}"))?;
    let native_bridge_value = context
        .resolve(native_bridge)
        .map_err(|error| anyhow::anyhow!("resolve generated native bridge Function: {error:?}"))?;

    let construct_state_ptr = (&*construct_state as *const NativeTransitionCallbackState)
        .cast_mut()
        .cast::<c_void>();
    let mut native_construct_descriptor =
        host_descriptor(0x6605, b"native.aot.construct-bridge", construct_state_ptr);
    native_construct_descriptor.effects |= EFFECT_MAY_REENTER;
    native_construct_descriptor.generic_callback = Some(native_transition_callback);
    // SAFETY: the boxed construction plan remains alive through all callback calls.
    let native_construct_slot =
        unsafe { context.register_c_host_function(&native_construct_descriptor) }.map_err(
            |error| anyhow::anyhow!("register generated native construct bridge: {error:?}"),
        )?;
    let native_construct_bridge = context
        .create_host_function(native_construct_slot)
        .map_err(|error| anyhow::anyhow!("create generated native construct bridge: {error:?}"))?;
    let native_construct_bridge_value = context
        .resolve(native_construct_bridge)
        .map_err(|error| anyhow::anyhow!("resolve generated native construct bridge: {error:?}"))?;

    let host_call_state_ptr = (&*host_call_state as *const NativeTransitionCallbackState)
        .cast_mut()
        .cast::<c_void>();
    let mut native_host_call_bridge_descriptor = host_descriptor(
        0x6611,
        b"native.aot.host-capability-bridge",
        host_call_state_ptr,
    );
    native_host_call_bridge_descriptor.effects |=
        EFFECT_MAY_ALLOCATE | EFFECT_MAY_GC | EFFECT_MAY_THROW | EFFECT_MAY_REENTER;
    native_host_call_bridge_descriptor.generic_callback = Some(native_transition_callback);
    // SAFETY: host_call_state is boxed and remains alive until after this slot is unregistered.
    let native_host_call_bridge_slot = unsafe {
        context.register_c_host_function(&native_host_call_bridge_descriptor)
    }
    .map_err(|error| anyhow::anyhow!("register native host-call bridge: {error:?}"))?;
    let native_host_call_bridge = context
        .create_host_function(native_host_call_bridge_slot)
        .map_err(|error| anyhow::anyhow!("create native host-call bridge: {error:?}"))?;
    let native_host_call_bridge_value = context
        .resolve(native_host_call_bridge)
        .map_err(|error| anyhow::anyhow!("resolve native host-call bridge: {error:?}"))?;

    let before_transition = context.heap_stats();
    let transition_report = context
        .execute_in_module(
            transition_module_id,
            &run_transition,
            &[native_bridge_value],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute OGM-66 native transition: {error:?}"))?;
    ensure!(
        matches!(
            transition_report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(56.0)
        ),
        "generated native transition did not preserve closure, receiver, argument or nested Rust callback: {:?}",
        transition_report.completion
    );
    let native_reentry_dispatches_after_main = reentry_native_dispatches.load(Ordering::Relaxed);
    ensure!(
        native_reentry_dispatches_after_main == 1,
        "Rust host re-entry must return through the shared native F64 dispatcher exactly once; observed={native_reentry_dispatches_after_main}"
    );
    let after_transition = context.heap_stats();

    let before_native_host_call = context.heap_stats();
    let host_call_report = context
        .execute_in_module(
            host_call_module_id,
            &run_native_host_call,
            &[native_host_call_bridge_value, Value::number(31.0)],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute ABI 1.8 native host-capability return: {error:?}"))?;
    ensure!(
        matches!(
            host_call_report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
        ),
        "ABI 1.8 native host.call did not preserve the registered capability's Normal result: {:?}",
        host_call_report.completion
    );

    let host_call_throw_report = context
        .execute_in_module(
            host_call_module_id,
            &run_native_host_call,
            &[native_host_call_bridge_value, Value::number(73.0)],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute ABI 1.8 native host-capability Throw: {error:?}"))?;
    ensure!(
        matches!(
            host_call_throw_report.completion,
            ExecutionCompletion::Throw(value) if value.as_number() == Some(-7.0)
        ),
        "ABI 1.8 native host.call did not preserve the registered capability's Throw completion: {:?}",
        host_call_throw_report.completion
    );

    let host_call_interrupt_report = context
        .execute_in_module(
            host_call_module_id,
            &run_native_host_call,
            &[native_host_call_bridge_value, Value::number(41.0)],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute ABI 1.8 native host-capability interruption: {error:?}"))?;
    ensure!(
        matches!(
            host_call_interrupt_report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ),
        "ABI 1.8 native host.call did not preserve the registered capability's Interrupted completion: {:?}",
        host_call_interrupt_report.completion
    );

    let after_native_host_call = context.heap_stats();
    let forced_host_call_collections =
        after_native_host_call.collections.saturating_sub(before_native_host_call.collections);
    ensure!(
        forced_host_call_collections >= 3,
        "all three ABI 1.8 host.call completion paths must force GC while native argument roots are live: collections={forced_host_call_collections}"
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "ABI 1.8 host.call left native frames or root slots after the nested completion"
    );
    println!(
        "OGM66_NATIVE_HOST_CALL_OK backend={backend} abi_minor={} capability=native.host.echo arguments=1 normal_result=42 throw_result=-7 interrupted=cancelled completion_modes=return,throw,interrupted forced_collections={} argument_rooted_across_gc=true native_frames_after=0",
        abi.minor,
        forced_host_call_collections
    );
    ensure!(
        after_transition.collections > before_transition.collections,
        "generated native transition did not force collection while its native frame was active"
    );
    let transition_roots = context.root_snapshot();
    ensure!(
        transition_roots.native_frames == 0 && transition_roots.native_frame_roots == 0,
        "generated native transition leaked native frame roots: {transition_roots:?}"
    );
    ensure!(
        context.native_frame_snapshots().is_empty(),
        "generated native transition leaked native frame snapshots"
    );

    let before_construct = context.heap_stats();
    let construct_report = context
        .execute_in_module(
            transition_module_id,
            &run_native_construct,
            &[native_construct_bridge_value],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute OGM-66 native standard construction: {error:?}")
        })?;
    ensure!(
        matches!(construct_report.completion, ExecutionCompletion::Return(value) if value.as_number() == Some(74.0)),
        "native standard construction did not preserve constructor this, arguments or prototype lookup: {:?}",
        construct_report.completion
    );
    let after_construct = context.heap_stats();
    ensure!(
        after_construct.collections > before_construct.collections,
        "native construction did not collect while the generated frame and constructor arguments were live"
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "native construction leaked frame roots after return"
    );

    let construct_primitive_report = context
        .execute_in_module(
            transition_module_id,
            &run_native_construct_primitive,
            &[native_construct_bridge_value],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute OGM-66 primitive constructor return: {error:?}")
        })?;
    ensure!(
        matches!(construct_primitive_report.completion, ExecutionCompletion::Return(value) if value.as_number() == Some(31.0)),
        "primitive constructor return incorrectly replaced the allocated this object: {:?}",
        construct_primitive_report.completion
    );

    let construct_object_report = context
        .execute_in_module(
            transition_module_id,
            &run_native_construct_object,
            &[native_construct_bridge_value],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute OGM-66 object constructor return: {error:?}"))?;
    ensure!(
        matches!(construct_object_report.completion, ExecutionCompletion::Return(value) if value.as_number() == Some(44.0)),
        "object constructor return did not replace the allocated this object: {:?}",
        construct_object_report.completion
    );

    let construct_throw_report = context
        .execute_in_module(
            transition_module_id,
            &run_native_construct_throw,
            &[native_construct_bridge_value],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute OGM-66 constructor Throw completion: {error:?}")
        })?;
    ensure!(
        matches!(construct_throw_report.completion, ExecutionCompletion::Throw(value) if value.as_number() == Some(97.0)),
        "constructor Throw was not propagated through the native callback boundary: {:?}",
        construct_throw_report.completion
    );

    let construct_non_constructor_report = context
        .execute_in_module(
            transition_module_id,
            &run_native_construct_non_constructor,
            &[native_construct_bridge_value],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute OGM-66 non-constructable function guard: {error:?}")
        })?;
    let non_constructor_error = match construct_non_constructor_report.completion {
        ExecutionCompletion::Throw(value) => value,
        completion => anyhow::bail!(
            "non-Function constructor should produce a TypeError Throw completion, got {completion:?}"
        ),
    };
    let non_constructor_message = String::from_utf16(
        &context
            .read_string_utf16(non_constructor_error)
            .map_err(|error| {
                anyhow::anyhow!("read non-Function constructor TypeError: {error:?}")
            })?,
    )
    .context("non-Function constructor TypeError contains a valid JavaScript string")?;
    ensure!(
        non_constructor_message == "TypeError: value is not a constructor",
        "unexpected non-Function constructor TypeError message: {non_constructor_message}"
    );
    let construct_roots = context.root_snapshot();
    ensure!(
        construct_roots.native_frames == 0
            && construct_roots.native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "native construct Throw/guard paths leaked native frame roots: {construct_roots:?}"
    );

    println!(
        "OGM66_NATIVE_CONSTRUCT_OK backend={backend} standard_new=true prototype=true primitive_return=true object_return=true throw=true non_constructor_type_error=true collection_during_constructor=true native_frames_after=0"
    );

    let primitive_report = context
        .execute_in_module(
            transition_module_id,
            &run_transition_primitive,
            &[native_bridge_value],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute OGM-66 immediate boxed argument/result transition: {error:?}")
        })?;
    ensure!(
        matches!(primitive_report.completion, ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)),
        "generated native transition did not preserve immediate boxed arguments/results: {:?}",
        primitive_report.completion
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "generated native immediate-value path leaked native frame roots"
    );

    let managed_report = context
        .execute_in_module(
            transition_module_id,
            &run_transition_managed,
            &[native_bridge_value],
            ExecutionRequest::default(),
        )
        .map_err(|error| {
            anyhow::anyhow!("execute OGM-66 managed completion root across forced GC: {error:?}")
        })?;
    ensure!(
        matches!(managed_report.completion, ExecutionCompletion::Return(value) if value.as_number() == Some(81.0)),
        "generated native transition did not preserve a managed completion value across post-call collection: {:?}",
        managed_report.completion
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "generated native managed-result path leaked native frame roots"
    );

    let throw_report = context
        .execute_in_module(
            transition_module_id,
            &run_transition_throw,
            &[native_bridge_value],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute OGM-66 Throw transition: {error:?}"))?;
    ensure!(
        matches!(
            throw_report.completion,
            ExecutionCompletion::Throw(value) if value.as_number() == Some(73.0)
        ),
        "generated native transition did not preserve nested JavaScript Throw: {:?}",
        throw_report.completion
    );
    let throw_roots = context.root_snapshot();
    ensure!(
        throw_roots.native_frames == 0 && throw_roots.native_frame_roots == 0,
        "generated native Throw path leaked native frame roots: {throw_roots:?}"
    );
    ensure!(
        context.native_frame_snapshots().is_empty(),
        "generated native Throw path leaked native frame snapshots"
    );
    context
        .collect()
        .map_err(|error| anyhow::anyhow!("collect after OGM-66 transition proof: {error:?}"))?;

    let cancel_report = context
        .execute_in_module(
            transition_module_id,
            &run_transition_cancel,
            &[native_bridge_value],
            ExecutionRequest {
                cancellation: Some(cancellation.clone()),
                ..ExecutionRequest::default()
            },
        )
        .map_err(|error| {
            anyhow::anyhow!("execute OGM-66 native cancellation transition: {error:?}")
        })?;
    ensure!(
        matches!(
            cancel_report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ),
        "generated native transition did not propagate nested cancellation: {:?}",
        cancel_report.completion
    );
    let cancel_roots = context.root_snapshot();
    ensure!(
        cancel_roots.native_frames == 0 && cancel_roots.native_frame_roots == 0,
        "generated native cancellation path leaked native frame roots: {cancel_roots:?}"
    );
    ensure!(
        context.native_frame_snapshots().is_empty(),
        "generated native cancellation path leaked native frame snapshots"
    );
    let native_reentry_calls_before_fuel = reentry_native_dispatches.load(Ordering::Relaxed);
    let fuel_transition_report = context
        .execute_in_module(
            transition_module_id,
            &run_transition_fuel,
            &[native_bridge_value, Value::number(1_000_000.0)],
            ExecutionRequest {
                instruction_budget: Some(64),
                ..ExecutionRequest::default()
            },
        )
        .map_err(|error| {
            anyhow::anyhow!("execute OGM-67 nested interpreter fuel probe: {error:?}")
        })?;
    ensure!(
        matches!(
            fuel_transition_report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::FuelExhausted)
        ),
        "generated OGM-66 native call boundary did not preserve nested interpreter fuel exhaustion: {:?}",
        fuel_transition_report.completion
    );
    ensure!(
        fuel_transition_report.instructions_executed == 64
            && fuel_transition_report.fuel_remaining == 0,
        "nested mixed-tier execution must consume the shared budget exactly without overshoot: executed={}, remaining={}",
        fuel_transition_report.instructions_executed,
        fuel_transition_report.fuel_remaining
    );
    let nested_native_dispatches = reentry_native_dispatches
        .load(Ordering::Relaxed)
        .saturating_sub(native_reentry_calls_before_fuel);
    ensure!(
        nested_native_dispatches > 0,
        "mixed native/interpreter fuel probe did not cross back into the native F64 dispatcher"
    );
    let fuel_transition_roots = context.root_snapshot();
    ensure!(
        fuel_transition_roots.native_frames == 0
            && fuel_transition_roots.native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "nested fuel exhaustion leaked generated native frames or GC roots: {fuel_transition_roots:?}"
    );
    println!(
        "OGM67_MIXED_NATIVE_INTERPRETER_FUEL_OK backend={backend} budget=64 executed={} remaining={} overshoot=0 native_frames_after=0 nested_native_dispatches={nested_native_dispatches}",
        fuel_transition_report.instructions_executed, fuel_transition_report.fuel_remaining
    );

    context
        .collect()
        .map_err(|error| anyhow::anyhow!("collect after OGM-66 cancellation cleanup: {error:?}"))?;

    context
        .release(native_bridge)
        .map_err(|error| anyhow::anyhow!("release generated native bridge: {error:?}"))?;
    context
        .unregister_host_function(native_bridge_slot)
        .map_err(|error| anyhow::anyhow!("unregister generated native bridge: {error:?}"))?;
    context
        .release(native_host_call_bridge)
        .map_err(|error| anyhow::anyhow!("release native host-call bridge: {error:?}"))?;
    context
        .unregister_host_function(native_host_call_bridge_slot)
        .map_err(|error| anyhow::anyhow!("unregister native host-call bridge: {error:?}"))?;
    context
        .unregister_host_function(native_host_call_echo_slot)
        .map_err(|error| anyhow::anyhow!("unregister inner native host capability: {error:?}"))?;
    context
        .release(inner_bridge)
        .map_err(|error| anyhow::anyhow!("release nested Rust service: {error:?}"))?;
    context
        .unregister_host_function(inner_slot)
        .map_err(|error| anyhow::anyhow!("unregister nested Rust service: {error:?}"))?;
    context
        .release(rust_reentry_handle)
        .map_err(|error| anyhow::anyhow!("release reentrant native Function root: {error:?}"))?;
    context
        .release(cancel_bridge)
        .map_err(|error| anyhow::anyhow!("release nested cancellation service: {error:?}"))?;
    context
        .unregister_host_function(cancel_slot)
        .map_err(|error| anyhow::anyhow!("unregister nested cancellation service: {error:?}"))?;

    println!(
        "OGM66_NATIVE_INTERPRETER_OK backend={backend} return=56 immediate=42 managed=81 throw=73 cancellation=cancelled forced_collections={} nested_rust_calls=1 native_reentrant_dispatches={native_reentry_dispatches_after_main}",
        after_transition.collections - before_transition.collections
    );

    let native_execution_callback_value = context
        .resolve(native_execution_function_handle)
        .map_err(|error| anyhow::anyhow!("resolve OGM-67 callback: {error:?}"))?;
    let native_execution_measure_value = context
        .resolve(native_execution_measure_handle)
        .map_err(|error| anyhow::anyhow!("resolve OGM-67 measurement callback: {error:?}"))?;

    // Measure the complete poll protocol against the equivalent unpolled loop.
    // Each sample includes Runtime frame enter/leave and exact root-map publication.
    let measure_report = context
        .execute_in_module(
            js_dispatch_module_id,
            &run_execution_id,
            &[
                native_execution_measure_value,
                Value::number(0.0),
                Value::number(128.0),
                Value::number(1.0),
            ],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute OGM-67 poll-overhead measurement: {error:?}"))?;
    ensure!(
        matches!(
            measure_report.completion,
            ExecutionCompletion::Return(value) if value.as_number() == Some(129.0)
        ),
        "OGM-67 measurement loop returned an unexpected result: {:?}",
        measure_report.completion
    );
    ensure!(
        measure_report.instructions_executed >= 7 * (5 * 128 + 4),
        "shared execution accounting omitted generated native work units"
    );
    ensure!(
        context.native_frame_snapshots().is_empty(),
        "OGM-67 measurement leaked native execution frames"
    );

    // Mixed interpreter/native fairness: changing only native loop iterations
    // must charge exactly five additional Core IR units per completed iteration.
    NATIVE_EXECUTION_LAST_POLL_COUNT.store(0, Ordering::Release);
    let short_report = context
        .execute_in_module(
            js_dispatch_module_id,
            &run_execution_id,
            &[
                native_execution_callback_value,
                Value::number(0.0),
                Value::number(0.0),
                Value::number(1.0),
            ],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute empty OGM-67 loop: {error:?}"))?;
    let short_native_polls = NATIVE_EXECUTION_LAST_POLL_COUNT.load(Ordering::Acquire);
    let mixed_report = context
        .execute_in_module(
            js_dispatch_module_id,
            &run_execution_id,
            &[
                native_execution_callback_value,
                Value::number(0.0),
                Value::number(10.0),
                Value::number(1.0),
            ],
            ExecutionRequest::default(),
        )
        .map_err(|error| anyhow::anyhow!("execute mixed OGM-67 loop: {error:?}"))?;
    let mixed_native_polls = NATIVE_EXECUTION_LAST_POLL_COUNT.load(Ordering::Acquire);
    ensure!(
        matches!(short_report.completion, ExecutionCompletion::Return(value) if value.as_number() == Some(1.0))
            && matches!(mixed_report.completion, ExecutionCompletion::Return(value) if value.as_number() == Some(11.0)),
        "OGM-67 native loop changed JavaScript Number results"
    );
    ensure!(
        mixed_report
            .instructions_executed
            .saturating_sub(short_report.instructions_executed)
            == 50,
        "mixed interpreter/native work was not charged to the shared fuel: short={}, mixed={}",
        short_report.instructions_executed,
        mixed_report.instructions_executed
    );
    let mixed_native_iterations = 10_u64;
    let native_polls_per_iteration = 5_u64;
    let mixed_native_poll_delta = mixed_native_polls.saturating_sub(short_native_polls);
    ensure!(
        mixed_native_poll_delta == mixed_native_iterations * native_polls_per_iteration,
        "ten completed native loop iterations must publish five CFG poll sites each: short={short_native_polls}, mixed={mixed_native_polls}, delta={mixed_native_poll_delta}"
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "normal OGM-67 native return leaked a frame"
    );

    // Exhaust the shared fuel from inside generated native code. A one-unit
    // poll interval proves no more than one canonical work unit can be overshot.
    let budget_report = context
        .execute_in_module(
            js_dispatch_module_id,
            &run_execution_id,
            &[
                native_execution_callback_value,
                Value::number(0.0),
                Value::number(1_000.0),
                Value::number(1.0),
            ],
            ExecutionRequest {
                instruction_budget: Some(80),
                ..ExecutionRequest::default()
            },
        )
        .map_err(|error| anyhow::anyhow!("execute OGM-67 fuel interruption: {error:?}"))?;
    ensure!(
        matches!(
            budget_report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::FuelExhausted)
        ),
        "generated native loop ignored the shared fuel budget: {:?}",
        budget_report.completion
    );
    ensure!(
        budget_report.instructions_executed == 80 && budget_report.fuel_remaining == 0,
        "OGM-67 one-unit polling must exhaust exactly at the configured fuel boundary: executed={}, remaining={}",
        budget_report.instructions_executed,
        budget_report.fuel_remaining
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "fuel interruption did not unwind the active native frame"
    );

    // Cancel after generated native execution has actually entered the poll loop.
    let cancellation = CancellationToken::new();
    let worker_cancellation = cancellation.clone();
    NATIVE_EXECUTION_CALLBACK_STARTED.store(false, Ordering::Release);
    NATIVE_EXECUTION_LAST_POLL_COUNT.store(0, Ordering::Release);
    let cancellation_worker = thread::spawn(move || {
        while !NATIVE_EXECUTION_CALLBACK_STARTED.load(Ordering::Acquire) {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(2));
        worker_cancellation.cancel();
    });
    let cancellation_report = context
        .execute_in_module(
            js_dispatch_module_id,
            &run_execution_id,
            &[
                native_execution_callback_value,
                Value::number(0.0),
                Value::number(100_000.0),
                Value::number(1.0),
            ],
            ExecutionRequest {
                instruction_budget: Some(10_000_000),
                cancellation: Some(cancellation),
                ..ExecutionRequest::default()
            },
        )
        .map_err(|error| anyhow::anyhow!("execute OGM-67 native cancellation: {error:?}"))?;
    cancellation_worker
        .join()
        .map_err(|_| anyhow::anyhow!("OGM-67 cancellation worker panicked"))?;
    ensure!(
        matches!(
            cancellation_report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ),
        "native cancellation was not observed at a generated poll: {:?}",
        cancellation_report.completion
    );
    ensure!(
        NATIVE_EXECUTION_LAST_POLL_COUNT.load(Ordering::Acquire) > 1,
        "cancellation must be observed after entering generated native code and executing polls"
    );
    ensure!(
        cancellation_report.instructions_executed > short_report.instructions_executed,
        "cancellation was observed before the generated native loop completed any iteration: short={}, cancelled={}",
        short_report.instructions_executed,
        cancellation_report.instructions_executed
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "cancellation did not unwind the active native frame"
    );

    // The same safe-point protocol observes a monotonic deadline without a
    // host cancellation thread. Keep a workload substantially longer than
    // the 50 ms budget, so normal completion cannot race deadline expiry.
    NATIVE_EXECUTION_CALLBACK_STARTED.store(false, Ordering::Release);
    NATIVE_EXECUTION_LAST_POLL_COUNT.store(0, Ordering::Release);
    let deadline_report = context
        .execute_in_module(
            js_dispatch_module_id,
            &run_execution_id,
            &[
                native_execution_callback_value,
                Value::number(0.0),
                Value::number(1_000_000.0),
                Value::number(1.0),
            ],
            ExecutionRequest {
                instruction_budget: Some(10_000_000),
                time_budget: Some(Duration::from_millis(50)),
                ..ExecutionRequest::default()
            },
        )
        .map_err(|error| anyhow::anyhow!("execute OGM-67 native deadline: {error:?}"))?;
    ensure!(
        NATIVE_EXECUTION_CALLBACK_STARTED.load(Ordering::Acquire)
            && NATIVE_EXECUTION_LAST_POLL_COUNT.load(Ordering::Acquire) > 1
            && deadline_report.instructions_executed > short_report.instructions_executed,
        "deadline test must execute at least one generated native loop iteration before expiry: short={}, deadline={}",
        short_report.instructions_executed,
        deadline_report.instructions_executed
    );
    ensure!(
        matches!(
            deadline_report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::DeadlineExceeded)
        ),
        "native polling did not observe the monotonic deadline: {:?}",
        deadline_report.completion
    );
    ensure!(
        context.root_snapshot().native_frames == 0
            && context.root_snapshot().native_frame_roots == 0
            && context.native_frame_snapshots().is_empty(),
        "deadline interruption did not unwind the active native frame"
    );

    println!(
        "OGM67_NATIVE_EXECUTION_OK backend={backend} abi_minor={} function_id={} safepoints={} root_slots={} budget_executed={} budget_overshoot={} cancellation_units={} deadline_units={} mixed_native_delta={mixed_native_poll_delta} mixed_native_iterations={mixed_native_iterations} native_polls_per_iteration={native_polls_per_iteration} short_native_polls={short_native_polls} mixed_native_polls={mixed_native_polls}",
        abi.minor,
        native_execution_metadata.function_id,
        native_execution_metadata.safepoints.len(),
        native_execution_metadata.root_slot_count,
        budget_report.instructions_executed,
        budget_report.instructions_executed.saturating_sub(80),
        cancellation_report.instructions_executed,
        deadline_report.instructions_executed
    );

    println!(
        "OGM68_HYBRID_RUNTIME_OK backend={backend} native_function_id={} dynamic_fallback_function_id={} string_result=value:42 number_result=42 manifest_functions={}",
        native_probe.function_id,
        dynamic_fallback.function_id,
        manifest.functions.len()
    );

    context
        .release(native_execution_function_handle)
        .map_err(|error| anyhow::anyhow!("release OGM-67 native execution Function: {error:?}"))?;
    context
        .release(native_execution_measure_handle)
        .map_err(|error| anyhow::anyhow!("release OGM-67 measurement Function: {error:?}"))?;
    context
        .unregister_host_function(native_execution_slot)
        .map_err(|error| {
            anyhow::anyhow!("unregister OGM-67 native execution callback: {error:?}")
        })?;
    context
        .unregister_host_function(native_execution_measure_slot)
        .map_err(|error| anyhow::anyhow!("unregister OGM-67 measurement callback: {error:?}"))?;

    context
        .release(normal_function)
        .map_err(|error| anyhow::anyhow!("release normal callback handle: {error:?}"))?;
    context
        .release(failure_function)
        .map_err(|error| anyhow::anyhow!("release failure callback handle: {error:?}"))?;
    context
        .release(panic_function)
        .map_err(|error| anyhow::anyhow!("release panic callback handle: {error:?}"))?;
    context
        .release(transport_error_function)
        .map_err(|error| anyhow::anyhow!("release transport-error callback handle: {error:?}"))?;
    context
        .release(cfg_left_function)
        .map_err(|error| anyhow::anyhow!("release CFG-left callback handle: {error:?}"))?;
    context
        .release(cfg_right_function)
        .map_err(|error| anyhow::anyhow!("release CFG-right callback handle: {error:?}"))?;
    context
        .release(property_read_function)
        .map_err(|error| anyhow::anyhow!("release property-read callback handle: {error:?}"))?;
    context
        .release(property_write_function)
        .map_err(|error| anyhow::anyhow!("release property-write callback handle: {error:?}"))?;
    context
        .unregister_host_function(normal_slot)
        .map_err(|error| anyhow::anyhow!("unregister normal callback: {error:?}"))?;
    context
        .unregister_host_function(failure_slot)
        .map_err(|error| anyhow::anyhow!("unregister failure callback: {error:?}"))?;
    context
        .unregister_host_function(panic_slot)
        .map_err(|error| anyhow::anyhow!("unregister panic callback: {error:?}"))?;
    context
        .unregister_host_function(transport_error_slot)
        .map_err(|error| anyhow::anyhow!("unregister transport-error callback: {error:?}"))?;
    context
        .unregister_host_function(cfg_left_slot)
        .map_err(|error| anyhow::anyhow!("unregister CFG-left callback: {error:?}"))?;
    context
        .unregister_host_function(cfg_right_slot)
        .map_err(|error| anyhow::anyhow!("unregister CFG-right callback: {error:?}"))?;
    context
        .unregister_host_function(property_read_slot)
        .map_err(|error| anyhow::anyhow!("unregister property-read callback: {error:?}"))?;
    context
        .unregister_host_function(property_write_slot)
        .map_err(|error| anyhow::anyhow!("unregister property-write callback: {error:?}"))?;

    println!(
        "OGM66_NATIVE_PROPERTY_READ_OK backend={backend} key=score portable=42 native=42 forced_collections={} receiver_kind=object invalid_utf8_rejected=true oversized_key_rejected=true primitive_receiver_rejected=true receiver_handle_released_before_post_read_safepoint=true",
        property_after.collections - property_baseline.collections
    );
    println!(
        "OGM52_NATIVE_PROPERTY_WRITE_OK backend={backend} key=score portable=managed-object native=managed-object receiver_rooted=true assigned_value_rooted_across_forced_gc=true result_is_assigned_value=true invalid_utf8_rejected=true oversized_key_rejected=true primitive_receiver_rejected=true stale_value_rejected=true forced_collections={}",
        property_write_after.collections - property_write_baseline.collections
    );
    println!(
        "OGM65_NATIVE_GC_OK backend={backend} function_id={} safepoints={} roots={} cfg_function_id={} cfg_safepoints={} cfg_roots={} live_objects={} collections={} reclaimed={}",
        metadata.function_id,
        metadata.safepoint_count,
        metadata.root_slot_count,
        cfg_metadata.function_id,
        cfg_metadata.safepoint_count,
        cfg_metadata.root_slot_count,
        context.heap_stats().live_objects,
        context.heap_stats().collections,
        context.heap_stats().reclaimed_objects
    );
    let _ = descriptor;
    Ok(())
}
