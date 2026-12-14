// Cargo-linked Rust host for the OGM-65 Cranelift/LLVM native GC proof.

#[path = "core_ir_lowering.rs"]
mod core_ir_lowering;

use anyhow::{Result, ensure};
use core_ir_lowering::{LoweringDecision, NativeFunction, lower_function};
use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    ABI_MINOR, ABI_VERSION, COMPLETION_NORMAL, COMPLETION_THROW, EFFECT_MAY_ALLOCATE,
    EFFECT_MAY_GC, EFFECT_MAY_THROW, Engine, EngineConfig, ExecutionCompletion, ExecutionRequest,
    NATIVE_ROOT_PROTOCOL_VERSION, OgmaCompletion, OgmaContextHandle, OgmaHandle,
    OgmaHostFunctionDescriptor, OgmaNativeFrameDescriptorV1, OgmaNativeFrameHandle,
    OgmaNativeRootSlotV1, OgmaNativeSafepointMapV1, OgmaRuntime, OgmaStatus, SIGNATURE_GENERIC,
    SIGNATURE_ID_GENERIC, ogma_abi_version, ogma_context_collect_unrooted,
    ogma_context_create_object, ogma_context_release_value, ogma_native_frame_enter,
    ogma_native_frame_retain_root,
};
use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
use ogma_runtime::ValueType;
use oxc_allocator::Allocator;
use std::{ffi::c_void, mem::size_of, ptr};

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

unsafe extern "C" {
    static ogma_ogm65_native_gc_metadata: NativeGcMetadataV1;
    static ogma_ogm65_cfg_gc_metadata: NativeGcCfgMetadataV1;

    fn ogma_ogm65_gc_probe(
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

fn validate_linked_metadata(function: &NativeFunction) -> Result<NativeGcMetadataV1> {
    // SAFETY: the linked object defines this immutable, aligned data symbol.
    let value = unsafe { ptr::read(ptr::addr_of!(ogma_ogm65_native_gc_metadata)) };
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

fn validate_linked_cfg_metadata(function: &NativeFunction) -> Result<NativeGcCfgMetadataV1> {
    // SAFETY: the linked CFG object defines this immutable, aligned data symbol.
    let value = unsafe { ptr::read(ptr::addr_of!(ogma_ogm65_cfg_gc_metadata)) };
    ensure!(value.magic == *b"OGMGC01\0", "linked CFG object has no OGMGC01 metadata");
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
    ensure!(value.safepoint_count == 10, "CFG join proof expects ten safepoints");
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
    let status = unsafe {
        ogma_native_frame_retain_root(
            runtime,
            &context,
            frame_out,
            0,
            &mut inspected,
        )
    };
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
    if completion.is_null() || arguments_len > 1 || (arguments_len != 0 && arguments.is_null()) {
        return OgmaStatus::INVALID_ARGUMENT;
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

    if user_data == ptr::addr_of!(CALLBACK_ERROR_MODE).cast_mut().cast::<c_void>() {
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
        let status = unsafe {
            ogma_context_create_object(runtime, &context, &mut temporary)
        };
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
            OgmaNativeRootSlotV1 { slot: 0, ..OgmaNativeRootSlotV1::default() },
            OgmaNativeRootSlotV1 { slot: 1, ..OgmaNativeRootSlotV1::default() },
            OgmaNativeRootSlotV1 { slot: 2, ..OgmaNativeRootSlotV1::default() },
            OgmaNativeRootSlotV1 { slot: 3, ..OgmaNativeRootSlotV1::default() },
        ];
        // The object is a real closure-captured managed reference from the interpreter.
        // SAFETY: callback ABI provides one readable handle when arguments_len == 1.
        roots[0].value = unsafe { *arguments };
        let mut frame = OgmaNativeFrameHandle::default();
        let mut result_handle = OgmaHandle::default();
        let (left, right) = if user_data == ptr::addr_of!(CFG_LEFT_MODE).cast_mut().cast::<c_void>() {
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
    compile_to_bytecode(&parsed)
        .expect("source compiles and verifies to OGMB")
        .functions
        .into_iter()
        .map(|function| function.artifact.bytes)
        .collect()
}

pub fn run(backend: &str) -> Result<()> {
    let abi = ogma_abi_version();
    ensure!(abi.major == ABI_VERSION && abi.minor == ABI_MINOR);
    ensure!(
        abi.features & (1 << 5) != 0,
        "Runtime does not advertise native shadow-root support"
    );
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

    let engine = Engine::new(EngineConfig::default())
        .map_err(|error| anyhow::anyhow!("create Engine: {error:?}"))?;
    let mut runtime = engine
        .create_runtime()
        .map_err(|error| anyhow::anyhow!("create Runtime: {error:?}"))?;
    let mut context = runtime
        .create_context()
        .map_err(|error| anyhow::anyhow!("create Context: {error:?}"))?;
    context
        .load_module(compile_module(
            "function run(callback) { var captured = {}; var nested = function() { return callback(captured); }; return nested(); }",
        ))
        .map_err(|error| anyhow::anyhow!("load JS callback dispatch module: {error:?}"))?;
    let function_id = context
        .functions()
        .map_err(|error| anyhow::anyhow!("enumerate JS entry points: {error:?}"))?
        .into_iter()
        .find(|function| function.name == "run")
        .ok_or_else(|| anyhow::anyhow!("missing run(callback) entry point"))?
        .id;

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
        ptr::addr_of!(CALLBACK_ERROR_MODE).cast_mut().cast::<c_void>(),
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

    let baseline = context.heap_stats();
    let callback = context
        .resolve(normal_function)
        .map_err(|error| anyhow::anyhow!("resolve normal callback: {error:?}"))?;
    let report = context
        .execute(&function_id, &[callback], ExecutionRequest::default())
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
    for (callback_handle, branch_label) in [
        (cfg_left_function, "left"),
        (cfg_right_function, "right"),
    ] {
        let callback = context
            .resolve(callback_handle)
            .map_err(|error| anyhow::anyhow!("resolve CFG-{branch_label} callback: {error:?}"))?;
        let report = context
            .execute(&function_id, &[callback], ExecutionRequest::default())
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
        .execute(&function_id, &[failure], ExecutionRequest::default())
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
    let transport_error_result =
        context.execute(&function_id, &[transport_error], ExecutionRequest::default());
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
    context
        .collect()
        .map_err(|error| anyhow::anyhow!("collect after callback transport-error cleanup: {error:?}"))?;

    let panic = context
        .resolve(panic_function)
        .map_err(|error| anyhow::anyhow!("resolve panic callback: {error:?}"))?;
    let panic_result = context.execute(&function_id, &[panic], ExecutionRequest::default());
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
