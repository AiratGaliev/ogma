//! OGM-65 backend-generated native shadow-root protocol proof.
//!
//! The generated machine-code entry imports the production embedding ABI,
//! registers a frame, transfers ownership from a callback handle into the
//! native root map, forces collection at two safepoints, then leaves the frame.
//! Both code generators also emit the immutable frame-map metadata symbol.

use anyhow::{Context as _, Result, anyhow};
use cranelift_codegen::{
    ir::{AbiParam, InstBuilder, UserFuncName, types},
    isa::TargetIsa,
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};
use inkwell::{
    AddressSpace, OptimizationLevel,
    context::Context,
    module::Linkage as LlvmLinkage,
    targets::{CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetMachine},
    types::BasicMetadataTypeEnum,
    values::BasicMetadataValueEnum,
};
use std::{fs, path::Path};

pub const ENTRY_SYMBOL: &str = "ogma_ogm65_gc_probe";
pub const METADATA_SYMBOL: &str = "ogma_ogm65_native_gc_metadata";
pub const FUNCTION_ID: u64 = 0x6501;
pub const ROOT_SLOT_COUNT: u32 = 1;
pub const SAFEPOINT_ENTRY: u32 = 0;
pub const SAFEPOINT_AFTER_RETAIN: u32 = 1;
pub const SAFEPOINT_AFTER_RELEASE: u32 = 2;
pub const COLLECT_FLAG: u32 = 1;

const METADATA_MAGIC: &[u8; 8] = b"OGMGC01\0";
const METADATA_HEADER_BYTES: u32 = 32;
const INLINE_MAP_BYTES: u32 = 24;
const SAFEPOINTS: [(u32, &[u32]); 3] = [
    (SAFEPOINT_ENTRY, &[0]),
    (SAFEPOINT_AFTER_RETAIN, &[0]),
    (SAFEPOINT_AFTER_RELEASE, &[]),
];

/// Encodes an immutable, fixed-width metadata section emitted into each object.
pub fn metadata_bytes() -> Vec<u8> {
    let mut bytes = Vec::with_capacity((METADATA_HEADER_BYTES + INLINE_MAP_BYTES * 3) as usize);
    bytes.extend_from_slice(METADATA_MAGIC);
    bytes.extend_from_slice(&(METADATA_HEADER_BYTES + INLINE_MAP_BYTES * 3).to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&FUNCTION_ID.to_le_bytes());
    bytes.extend_from_slice(&ROOT_SLOT_COUNT.to_le_bytes());
    bytes.extend_from_slice(&(SAFEPOINTS.len() as u32).to_le_bytes());
    for (id, slots) in SAFEPOINTS {
        bytes.extend_from_slice(&INLINE_MAP_BYTES.to_le_bytes());
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&(slots.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(&slots.first().copied().unwrap_or_default().to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
    }
    bytes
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

/// Emits a Cranelift PIC object containing the OGM-65 native frame protocol.
pub fn emit_cranelift(path: &Path) -> Result<()> {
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

    let mut signature = module.make_signature();
    for _ in 0..6 {
        signature.params.push(AbiParam::new(types::I64));
    }
    signature.returns.push(AbiParam::new(types::I32));
    let function_id = module.declare_function(ENTRY_SYMBOL, Linkage::Export, &signature)?;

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
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let parameters = builder.block_params(entry).to_vec();
        let runtime = parameters[0];
        let context_handle = parameters[1];
        let descriptor = parameters[2];
        let roots = parameters[3];
        let frame_out = parameters[4];
        let value_handle = parameters[5];
        let root_value_handle = builder.ins().iadd_imm(roots, 8);

        let mut aggregate = builder.ins().iconst(types::I32, 0);
        let entry_safepoint = builder.ins().iconst(types::I32, SAFEPOINT_ENTRY as i64);
        let after_retain_safepoint = builder
            .ins()
            .iconst(types::I32, SAFEPOINT_AFTER_RETAIN as i64);
        let after_release_safepoint = builder
            .ins()
            .iconst(types::I32, SAFEPOINT_AFTER_RELEASE as i64);
        let collect_flag = builder.ins().iconst(types::I32, COLLECT_FLAG as i64);
        let no_roots = builder.ins().iconst(types::I64, 0);
        let one_root = builder.ins().iconst(types::I64, 1);
        let root_slot_zero = builder.ins().iconst(types::I32, 0);
        let call_helper = |builder: &mut FunctionBuilder<'_>,
                           module: &mut ObjectModule,
                           helper: cranelift_module::FuncId,
                           arguments: &[cranelift_codegen::ir::Value],
                           aggregate: cranelift_codegen::ir::Value| {
            let reference = module.declare_func_in_func(helper, builder.func);
            let call = builder.ins().call(reference, arguments);
            let status = builder.inst_results(call)[0];
            builder.ins().bor(aggregate, status)
        };

        let status = call_helper(
            &mut builder,
            &mut module,
            enter,
            &[
                runtime,
                context_handle,
                descriptor,
                entry_safepoint,
                roots,
                one_root,
                frame_out,
            ],
            aggregate,
        );
        aggregate = status;
        let status = call_helper(
            &mut builder,
            &mut module,
            release,
            &[runtime, context_handle, value_handle],
            aggregate,
        );
        aggregate = status;
        let status = call_helper(
            &mut builder,
            &mut module,
            retain,
            &[
                runtime,
                context_handle,
                frame_out,
                root_slot_zero,
                root_value_handle,
            ],
            aggregate,
        );
        aggregate = status;
        let status = call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                after_retain_safepoint,
                collect_flag,
                roots,
                one_root,
            ],
            aggregate,
        );
        aggregate = status;
        let status = call_helper(
            &mut builder,
            &mut module,
            release,
            &[runtime, context_handle, root_value_handle],
            aggregate,
        );
        aggregate = status;
        let status = call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                after_release_safepoint,
                collect_flag,
                roots,
                no_roots,
            ],
            aggregate,
        );
        aggregate = status;
        let status = call_helper(
            &mut builder,
            &mut module,
            leave,
            &[runtime, context_handle, frame_out],
            aggregate,
        );
        builder.ins().return_(&[status]);
        builder.seal_all_blocks();
        builder.finalize(frontend_config);
    }
    module.define_function(function_id, &mut context)?;
    module.clear_context(&mut context);

    let metadata = module.declare_data(METADATA_SYMBOL, Linkage::Export, true, false)?;
    let mut metadata_description = DataDescription::new();
    metadata_description.define(metadata_bytes().into_boxed_slice());
    metadata_description.set_align(8);
    module.define_data(metadata, &metadata_description)?;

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

/// Emits an LLVM PIC object containing the same OGM-65 native frame protocol.
pub fn emit_llvm(path: &Path) -> Result<()> {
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
        .context("create LLVM OGM-65 target machine")?;
    let context = Context::create();
    let module = context.create_module("ogma_ogm65_native_gc");
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    let pointer = context.ptr_type(AddressSpace::default());
    let i32_type = context.i32_type();
    let i64_type = context.i64_type();
    let pointer_type: inkwell::types::BasicTypeEnum<'_> = pointer.into();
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
    let native = module.add_function(ENTRY_SYMBOL, native_type, None);

    let enter_type = llvm_helper_type(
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
    );
    let release_type = llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]);
    let retain_type = llvm_helper_type(
        &context,
        &[
            pointer_type,
            pointer_type,
            pointer_type,
            i32_type.into(),
            pointer_type,
        ],
    );
    let safepoint_type = llvm_helper_type(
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
    );
    let leave_type = llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]);
    let enter = module.add_function("ogma_native_frame_enter", enter_type, None);
    let release = module.add_function("ogma_context_release_value", release_type, None);
    let retain = module.add_function("ogma_native_frame_retain_root", retain_type, None);
    let safepoint = module.add_function("ogma_native_frame_safepoint", safepoint_type, None);
    let leave = module.add_function("ogma_native_frame_leave", leave_type, None);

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
    let value_handle = args[5].into_pointer_value();
    let mut aggregate = i32_type.const_zero();

    let call = |builder: &inkwell::builder::Builder<'_>,
                function: inkwell::values::FunctionValue<'_>,
                arguments: &[BasicMetadataValueEnum<'_>],
                aggregate: inkwell::values::IntValue<'_>,
                name: &str|
     -> Result<inkwell::values::IntValue<'_>> {
        let value = builder
            .build_call(function, arguments, name)?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| anyhow!("LLVM helper {name} has no basic status result"))?
            .into_int_value();
        Ok(builder.build_or(aggregate, value, &format!("{name}_aggregate"))?)
    };

    aggregate = call(
        &builder,
        enter,
        &[
            runtime.into(),
            context_handle.into(),
            descriptor.into(),
            i32_type.const_int(SAFEPOINT_ENTRY as u64, false).into(),
            roots.into(),
            i64_type.const_int(1, false).into(),
            frame_out.into(),
        ],
        aggregate,
        "native_frame_enter",
    )?;
    aggregate = call(
        &builder,
        release,
        &[runtime.into(), context_handle.into(), value_handle.into()],
        aggregate,
        "release_initial_handle",
    )?;
    let root_value_handle = unsafe {
        builder.build_gep(
            context.i8_type(),
            roots,
            &[i64_type.const_int(8, false)],
            "root_value_handle",
        )?
    };
    aggregate = call(
        &builder,
        retain,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_zero().into(),
            root_value_handle.into(),
        ],
        aggregate,
        "retain_native_root",
    )?;
    aggregate = call(
        &builder,
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(SAFEPOINT_AFTER_RETAIN as u64, false)
                .into(),
            i32_type.const_int(COLLECT_FLAG as u64, false).into(),
            roots.into(),
            i64_type.const_int(1, false).into(),
        ],
        aggregate,
        "collect_with_native_root",
    )?;
    aggregate = call(
        &builder,
        release,
        &[
            runtime.into(),
            context_handle.into(),
            root_value_handle.into(),
        ],
        aggregate,
        "release_retained_handle",
    )?;
    aggregate = call(
        &builder,
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(SAFEPOINT_AFTER_RELEASE as u64, false)
                .into(),
            i32_type.const_int(COLLECT_FLAG as u64, false).into(),
            roots.into(),
            i64_type.const_zero().into(),
        ],
        aggregate,
        "collect_after_last_native_root",
    )?;
    aggregate = call(
        &builder,
        leave,
        &[runtime.into(), context_handle.into(), frame_out.into()],
        aggregate,
        "native_frame_leave",
    )?;
    builder.build_return(Some(&aggregate))?;
    module
        .verify()
        .map_err(|error| anyhow!("LLVM OGM-65 module verification failed: {error}"))?;

    let bytes = metadata_bytes();
    let array_type = context.i8_type().array_type(bytes.len() as u32);
    let metadata = module.add_global(array_type, None, METADATA_SYMBOL);
    let constants = bytes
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
