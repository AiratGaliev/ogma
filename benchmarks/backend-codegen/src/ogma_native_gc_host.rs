// Cargo-linked Rust host for the OGM-65 Cranelift/LLVM native GC proof.

use anyhow::{Result, ensure};
use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    ABI_MINOR, ABI_VERSION, COMPLETION_NORMAL, COMPLETION_THROW, EFFECT_MAY_ALLOCATE, EFFECT_MAY_GC,
    EFFECT_MAY_THROW, Engine, EngineConfig, ExecutionCompletion, ExecutionRequest,
    NATIVE_ROOT_PROTOCOL_VERSION, OgmaCompletion, OgmaContextHandle, OgmaHandle,
    OgmaHostFunctionDescriptor, OgmaNativeFrameDescriptorV1, OgmaNativeFrameHandle,
    OgmaNativeRootSlotV1, OgmaNativeSafepointMapV1, OgmaRuntime, OgmaStatus, SIGNATURE_GENERIC,
    SIGNATURE_ID_GENERIC, ogma_abi_version, ogma_context_create_object,
};
use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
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
    maps: [InlineSafepointV1; 3],
}

unsafe extern "C" {
    static ogma_ogm65_native_gc_metadata: NativeGcMetadataV1;

    fn ogma_ogm65_gc_probe(
        runtime: *const c_void,
        context: *const OgmaContextHandle,
        descriptor: *const OgmaNativeFrameDescriptorV1,
        roots: *const OgmaNativeRootSlotV1,
        frame_out: *mut OgmaNativeFrameHandle,
        value_handle: *mut OgmaHandle,
    ) -> OgmaStatus;
}

static LIVE_SLOT_ZERO: [u32; 1] = [0];
static FAIL_MODE: u8 = 1;
static PANIC_MODE: u8 = 2;

fn metadata() -> Result<NativeGcMetadataV1> {
    // SAFETY: the linked native object defines this immutable, aligned data symbol.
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
    ensure!(
        value.function_id != 0,
        "native GC metadata has an empty function ID"
    );
    ensure!(
        value.root_slot_count == 1,
        "proof expects one native root slot"
    );
    ensure!(value.safepoint_count == 3, "proof expects three safepoints");
    for (index, expected_id) in [0, 1, 2].into_iter().enumerate() {
        let map = value.maps[index];
        ensure!(map.struct_size == size_of::<InlineSafepointV1>() as u32);
        ensure!(map.safepoint_id == expected_id);
        ensure!(map.reserved == 0);
        ensure!(map.live_slot_count <= 1);
        if index < 2 {
            ensure!(map.live_slot_count == 1 && map.live_slots[0] == 0);
        } else {
            ensure!(map.live_slot_count == 0);
        }
    }
    Ok(value)
}

fn runtime_maps(metadata: &NativeGcMetadataV1) -> [OgmaNativeSafepointMapV1; 3] {
    [
        OgmaNativeSafepointMapV1 {
            struct_size: size_of::<OgmaNativeSafepointMapV1>() as u32,
            safepoint_id: metadata.maps[0].safepoint_id,
            live_slot_count: metadata.maps[0].live_slot_count,
            reserved: 0,
            live_slots: LIVE_SLOT_ZERO.as_ptr(),
        },
        OgmaNativeSafepointMapV1 {
            struct_size: size_of::<OgmaNativeSafepointMapV1>() as u32,
            safepoint_id: metadata.maps[1].safepoint_id,
            live_slot_count: metadata.maps[1].live_slot_count,
            reserved: 0,
            live_slots: LIVE_SLOT_ZERO.as_ptr(),
        },
        OgmaNativeSafepointMapV1 {
            struct_size: size_of::<OgmaNativeSafepointMapV1>() as u32,
            safepoint_id: metadata.maps[2].safepoint_id,
            live_slot_count: 0,
            reserved: 0,
            live_slots: ptr::null(),
        },
    ]
}

fn runtime_descriptor(
    metadata: &NativeGcMetadataV1,
    maps: &[OgmaNativeSafepointMapV1; 3],
) -> OgmaNativeFrameDescriptorV1 {
    OgmaNativeFrameDescriptorV1 {
        struct_size: size_of::<OgmaNativeFrameDescriptorV1>() as u32,
        protocol_version: metadata.protocol_version,
        function_id: metadata.function_id,
        root_slot_count: metadata.root_slot_count,
        safepoint_count: metadata.safepoint_count,
        safepoints: maps.as_ptr(),
    }
}

unsafe fn enter_unclosed_native_frame(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    frame_out: &mut OgmaNativeFrameHandle,
) -> OgmaStatus {
    let metadata = match metadata() {
        Ok(value) => value,
        Err(_) => return OgmaStatus::INTERNAL_ERROR,
    };
    let maps = runtime_maps(&metadata);
    let descriptor = runtime_descriptor(&metadata, &maps);
    let mut roots = OgmaNativeRootSlotV1 {
        slot: 0,
        ..OgmaNativeRootSlotV1::default()
    };
    // SAFETY: runtime/context belong to this active C callback.
    let status = unsafe { ogma_context_create_object(runtime, &context, &mut roots.value) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: descriptor and maps are live for the duration of this call.
    unsafe {
        ogma_embedding::ogma_native_frame_enter(
            runtime,
            &context,
            &descriptor,
            0,
            &roots,
            1,
            frame_out,
        )
    }
}

unsafe extern "C-unwind" fn native_gc_callback(
    runtime: *const OgmaRuntime,
    context: OgmaContextHandle,
    _arguments: *const OgmaHandle,
    arguments_len: usize,
    completion: *mut OgmaCompletion,
    user_data: *mut c_void,
) -> OgmaStatus {
    if completion.is_null() || arguments_len != 0 {
        return OgmaStatus::INVALID_ARGUMENT;
    }
    if user_data == ptr::addr_of!(FAIL_MODE).cast_mut().cast::<c_void>() {
        let mut frame = OgmaNativeFrameHandle::default();
        // SAFETY: this callback is running inside an active Ogma HostCallContext.
        let status = unsafe { enter_unclosed_native_frame(runtime, context, &mut frame) };
        if status != OgmaStatus::OK {
            return status;
        }
        // A JavaScript throw is a valid script completion, not a callback transport
        // failure. The active callback guard must still clean up this unclosed frame.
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
    if user_data == ptr::addr_of!(PANIC_MODE).cast_mut().cast::<c_void>() {
        let mut frame = OgmaNativeFrameHandle::default();
        // SAFETY: this callback is running inside an active Ogma HostCallContext.
        let status = unsafe { enter_unclosed_native_frame(runtime, context, &mut frame) };
        if status != OgmaStatus::OK {
            return status;
        }
        panic!("intentional OGM-65 callback unwind after registering a native frame");
    }

    let native_metadata = match metadata() {
        Ok(value) => value,
        Err(_) => return OgmaStatus::INTERNAL_ERROR,
    };
    let maps = runtime_maps(&native_metadata);
    let descriptor = runtime_descriptor(&native_metadata, &maps);
    let mut roots = OgmaNativeRootSlotV1::default();
    let mut frame = OgmaNativeFrameHandle::default();
    roots.slot = 0;
    // SAFETY: runtime/context belong to this active callback; output is local.
    let status = unsafe { ogma_context_create_object(runtime, &context, &mut roots.value) };
    if status != OgmaStatus::OK {
        return status;
    }
    // SAFETY: all descriptor arrays and pointer arguments remain valid throughout the call.
    let status = unsafe {
        ogma_ogm65_gc_probe(
            runtime.cast::<c_void>(),
            &context,
            &descriptor,
            &roots,
            &mut frame,
            &mut roots.value,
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
            value: OgmaHandle::default(),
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
    let metadata = metadata()?;
    ensure!(
        size_of::<NativeGcMetadataV1>() == 104,
        "host/native metadata layout changed unexpectedly"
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
            "function run(callback) { return callback(); }",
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
    // SAFETY: descriptors and callback/user_data storage remain valid until Context is dropped.
    let normal_slot = unsafe { context.register_c_host_function(&normal_descriptor) }
        .map_err(|error| anyhow::anyhow!("register linked native GC callback: {error:?}"))?;
    // SAFETY: static mode markers remain valid for the entire Context lifetime.
    let failure_slot = unsafe { context.register_c_host_function(&failure_descriptor) }
        .map_err(|error| anyhow::anyhow!("register early-error callback: {error:?}"))?;
    // SAFETY: static mode markers remain valid for the entire Context lifetime.
    let panic_slot = unsafe { context.register_c_host_function(&panic_descriptor) }
        .map_err(|error| anyhow::anyhow!("register unwind callback: {error:?}"))?;
    let normal_function = context
        .create_host_function(normal_slot)
        .map_err(|error| anyhow::anyhow!("create normal callback handle: {error:?}"))?;
    let failure_function = context
        .create_host_function(failure_slot)
        .map_err(|error| anyhow::anyhow!("create failure callback handle: {error:?}"))?;
    let panic_function = context
        .create_host_function(panic_slot)
        .map_err(|error| anyhow::anyhow!("create panic callback handle: {error:?}"))?;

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
        matches!(report.completion, ExecutionCompletion::Return(value) if value.is_undefined()),
        "native callback did not complete normally: {:?}",
        report.completion
    );
    let after_normal = context.heap_stats();
    ensure!(
        after_normal.collections >= baseline.collections + 2,
        "native code did not force both declared safepoint collections"
    );
    ensure!(
        after_normal.reclaimed_objects > baseline.reclaimed_objects,
        "the object with an empty final native map was not reclaimed"
    );
    let roots = context.root_snapshot();
    ensure!(roots.native_frames == 0 && roots.native_frame_roots == 0);
    ensure!(context.native_frame_snapshots().is_empty());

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

    let panic = context
        .resolve(panic_function)
        .map_err(|error| anyhow::anyhow!("resolve panic callback: {error:?}"))?;
    let panicked = context
        .execute(&function_id, &[panic], ExecutionRequest::default())
        .map_err(|error| {
            anyhow::anyhow!(
                "execute callback that unwinds with a registered native frame: {error:?}"
            )
        })?;
    ensure!(matches!(panicked.completion, ExecutionCompletion::Throw(_)));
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
        .unregister_host_function(normal_slot)
        .map_err(|error| anyhow::anyhow!("unregister normal callback: {error:?}"))?;
    context
        .unregister_host_function(failure_slot)
        .map_err(|error| anyhow::anyhow!("unregister failure callback: {error:?}"))?;
    context
        .unregister_host_function(panic_slot)
        .map_err(|error| anyhow::anyhow!("unregister panic callback: {error:?}"))?;

    println!(
        "OGM65_NATIVE_GC_OK backend={backend} function_id={} safepoints={} live_objects={} collections={} reclaimed={}",
        metadata.function_id,
        metadata.safepoint_count,
        context.heap_stats().live_objects,
        context.heap_stats().collections,
        context.heap_stats().reclaimed_objects
    );
    Ok(())
}
