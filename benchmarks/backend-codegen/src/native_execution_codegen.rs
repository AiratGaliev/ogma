//! OGM-67 native execution poll codegen for the verified Number/F64 loop fixture.
//!
//! This proof emits the canonical Core IR loop-carried fixture through both
//! backend candidates. Every completed Core IR operation/terminator is charged
//! as one logical work unit to the active interpreter execution state. The
//! fixture has no GC-managed values; all root maps are therefore exactly empty.
use crate::core_ir_lowering::{
    NativeArithmetic, NativeComparison, NativeFunction, NativeOperation, NativeTerminator,
    NativeType, verify_native_function,
};
use anyhow::{Context as _, Result, ensure};
use cranelift_codegen::{
    ir::{
        AbiParam, BlockArg, InstBuilder, MemFlagsData, UserFuncName,
        condcodes::{FloatCC, IntCC},
        types,
    },
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, FuncId, Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};
use inkwell::{
    AddressSpace, FloatPredicate, IntPredicate, OptimizationLevel,
    context::Context,
    module::Linkage as LlvmLinkage,
    targets::{CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetMachine},
    types::BasicMetadataTypeEnum,
    values::BasicMetadataValueEnum,
};
use std::{fs, path::Path};

pub const ENTRY_SYMBOL: &str = "ogma_ogm67_native_loop_probe";
pub const BASELINE_SYMBOL: &str = "ogma_ogm67_native_loop_baseline";
pub const METADATA_SYMBOL: &str = "ogma_ogm67_native_execution_metadata";
const METADATA_MAGIC: &[u8; 8] = b"OGM67EX1";
const METADATA_BYTES: u32 = 80;
pub use crate::core_ir_lowering::MAX_NATIVE_WORK_UNITS_PER_POLL as MAX_WORK_UNITS_PER_POLL;

/// Safepoint IDs for one verified native loop, sourced only from Core IR liveness.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeExecutionCodegenPlan {
    pub function_id: u64,
    pub entry: u32,
    pub entry_to_loop: u32,
    pub loop_header: u32,
    pub loop_to_body: u32,
    pub increment_after: u32,
    pub conversion_after: u32,
    pub body_to_loop: u32,
    pub loop_to_exit: u32,
    pub function_return: u32,
    pub cleanup: u32,
}

fn safepoint(
    function: &NativeFunction,
    kind: &str,
    block_id: Option<&str>,
    instruction_id: Option<&str>,
    edge_target: Option<&str>,
) -> Result<u32> {
    let maps = function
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
        maps.len() == 1,
        "expected one {kind} map at block={block_id:?}, instruction={instruction_id:?}, edge={edge_target:?}; found {}",
        maps.len()
    );
    let map = maps[0];
    ensure!(
        map.live_values.is_empty() && map.live_slots.is_empty(),
        "OGM-67 numeric-loop proof requires an exact empty root map at every poll; map {} contains {:?}",
        map.id,
        map.live_values
    );
    Ok(map.id)
}

/// Validate the exact supported Core IR loop before emitting either candidate.
pub fn build_codegen_plan(function: &NativeFunction) -> Result<NativeExecutionCodegenPlan> {
    verify_native_function(function).context("verify OGM-67 Core IR native loop")?;
    ensure!(
        function.id == "fn_loop_carried"
            && function.return_type == NativeType::F64
            && function.parameters.len() == 3
            && function.parameters[0].id == "start"
            && function.parameters[0].value_type == NativeType::F64
            && function.parameters[1].id == "limit"
            && function.parameters[1].value_type == NativeType::F64
            && function.parameters[2].id == "step"
            && function.parameters[2].value_type == NativeType::F64,
        "OGM-67 proof requires the canonical three-parameter Number/F64 loop fixture"
    );
    ensure!(
        function.gc_frame.root_slot_count == 0,
        "OGM-67 numeric-loop proof must not contain GC-managed live values"
    );
    ensure!(
        function.blocks.len() == 4,
        "expected entry/loop/body/exit CFG blocks"
    );

    let entry = function
        .blocks
        .iter()
        .find(|block| block.id == "entry")
        .context("missing Core IR entry block")?;
    let loop_block = function
        .blocks
        .iter()
        .find(|block| block.id == "loop")
        .context("missing Core IR loop block")?;
    let body = function
        .blocks
        .iter()
        .find(|block| block.id == "body")
        .context("missing Core IR body block")?;
    let exit = function
        .blocks
        .iter()
        .find(|block| block.id == "exit")
        .context("missing Core IR exit block")?;

    ensure!(
        entry.instructions.is_empty(),
        "loop entry must not contain unaccounted operations"
    );
    ensure!(
        matches!(
            &entry.terminator,
            NativeTerminator::Jump { target, arguments, .. }
                if target == "loop" && arguments == &["start".to_owned(), "limit".to_owned()]
        ),
        "entry must transfer start/limit into the loop header"
    );

    ensure!(
        loop_block.instructions.len() == 1
            && matches!(
                &loop_block.instructions[0].operation,
                NativeOperation::Compare {
                    comparison: NativeComparison::NumberEqual,
                    left,
                    right
                } if left == "current" && right == "loop_limit"
            ),
        "loop header must contain the verified Number strict-equality comparison"
    );
    ensure!(
        matches!(
            &loop_block.terminator,
            NativeTerminator::Branch {
                condition,
                then_target,
                else_target,
                ..
            } if condition == "done" && then_target == "exit" && else_target == "body"
        ),
        "loop header must branch to exit/body using the verified condition"
    );

    ensure!(
        body.instructions.len() == 2,
        "loop body must have exactly add and ToNumber operations"
    );
    ensure!(
        matches!(
            &body.instructions[0].operation,
            NativeOperation::Arithmetic {
                arithmetic: NativeArithmetic::Add,
                left,
                right
            } if left == "body_current" && right == "step"
        ) && body.instructions[0].result == "incremented"
            && body.instructions[0].result_type == NativeType::F64
            && body.instructions[0].exception_flow_elided,
        "loop body must contain proven-pure Number/F64 addition"
    );
    ensure!(
        matches!(
            &body.instructions[1].operation,
            NativeOperation::Copy { value } if value == "incremented"
        ) && body.instructions[1].result == "next_current"
            && body.instructions[1].result_type == NativeType::F64
            && body.instructions[1].exception_flow_elided,
        "loop body must contain the proven Number ToNumber identity"
    );
    ensure!(
        matches!(
            &body.terminator,
            NativeTerminator::Jump { target, arguments, .. }
                if target == "loop" && arguments == &["next_current".to_owned(), "body_limit".to_owned()]
        ),
        "loop body must return to the same loop header"
    );

    ensure!(
        exit.instructions.is_empty(),
        "loop exit must not contain unaccounted operations"
    );
    ensure!(
        matches!(&exit.terminator, NativeTerminator::Return { value, .. } if value == "final_value"),
        "loop exit must return the loop-carried Number"
    );

    Ok(NativeExecutionCodegenPlan {
        function_id: function.gc_frame.function_id,
        entry: safepoint(function, "FunctionEntry", Some("entry"), None, None)?,
        entry_to_loop: safepoint(
            function,
            "ControlFlowEdge",
            Some("entry"),
            None,
            Some("loop"),
        )?,
        loop_header: safepoint(function, "BlockEntry", Some("loop"), None, None)?,
        loop_to_body: safepoint(
            function,
            "ControlFlowEdge",
            Some("loop"),
            None,
            Some("body"),
        )?,
        increment_after: safepoint(
            function,
            "InstructionAfter",
            Some("body"),
            Some("increment"),
            None,
        )?,
        conversion_after: safepoint(
            function,
            "InstructionAfter",
            Some("body"),
            Some("convert_increment"),
            None,
        )?,
        body_to_loop: safepoint(
            function,
            "ControlFlowEdge",
            Some("body"),
            None,
            Some("loop"),
        )?,
        loop_to_exit: safepoint(
            function,
            "ControlFlowEdge",
            Some("loop"),
            None,
            Some("exit"),
        )?,
        function_return: safepoint(function, "FunctionReturn", Some("exit"), None, None)?,
        cleanup: safepoint(function, "FrameCleanup", None, None, None)?,
    })
}

/// Export a deterministic, versioned record of the poll maps embedded in an object.
pub fn metadata_bytes(plan: &NativeExecutionCodegenPlan) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(METADATA_BYTES as usize);
    bytes.extend_from_slice(METADATA_MAGIC);
    bytes.extend_from_slice(&METADATA_BYTES.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes()); // native root protocol version
    bytes.extend_from_slice(&plan.function_id.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes()); // no GC root slots in this numeric fixture
    bytes.extend_from_slice(&1_u32.to_le_bytes()); // canonical Core IR work-unit accounting version
    bytes.extend_from_slice(&MAX_WORK_UNITS_PER_POLL.to_le_bytes()); // maximum canonical work units in one poll chunk
    for id in [
        plan.entry,
        plan.entry_to_loop,
        plan.loop_header,
        plan.loop_to_body,
        plan.increment_after,
        plan.conversion_after,
        plan.body_to_loop,
        plan.loop_to_exit,
        plan.function_return,
        plan.cleanup,
    ] {
        bytes.extend_from_slice(&id.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u32.to_le_bytes()); // reserved, must remain zero
    debug_assert_eq!(bytes.len(), METADATA_BYTES as usize);
    bytes
}

fn clif_import(
    module: &mut ObjectModule,
    symbol: &str,
    parameters: &[types::Type],
) -> Result<FuncId> {
    let mut signature = module.make_signature();
    signature
        .params
        .extend(parameters.iter().copied().map(AbiParam::new));
    signature.returns.push(AbiParam::new(types::I32));
    Ok(module.declare_function(symbol, Linkage::Import, &signature)?)
}

fn clif_status_call(
    builder: &mut FunctionBuilder<'_>,
    module: &mut ObjectModule,
    helper: FuncId,
    arguments: &[cranelift_codegen::ir::Value],
) -> cranelift_codegen::ir::Value {
    let reference = module.declare_func_in_func(helper, builder.func);
    let call = builder.ins().call(reference, arguments);
    let status = builder.inst_results(call)[0];
    let succeeded = builder.ins().icmp_imm_u(IntCC::Equal, status, 0);
    let success = builder.create_block();
    let failure = builder.create_block();
    builder.ins().brif(succeeded, success, &[], failure, &[]);
    builder.switch_to_block(failure);
    builder.ins().return_(&[status]);
    builder.switch_to_block(success);
    status
}

#[allow(clippy::too_many_arguments)]
fn clif_poll(
    builder: &mut FunctionBuilder<'_>,
    module: &mut ObjectModule,
    poll: FuncId,
    runtime: cranelift_codegen::ir::Value,
    context: cranelift_codegen::ir::Value,
    frame_out: cranelift_codegen::ir::Value,
    out_interrupt: cranelift_codegen::ir::Value,
    poll_count: cranelift_codegen::ir::Value,
    cleanup: cranelift_codegen::ir::Block,
    current: cranelift_codegen::ir::Value,
    map_id: u32,
    completed: u64,
    will_continue: bool,
) {
    let map = builder.ins().iconst(types::I32, i64::from(map_id));
    let null = builder.ins().iconst(types::I64, 0);
    let work = builder.ins().iconst(types::I64, completed as i64);
    let continuation = builder.ins().iconst(types::I32, i64::from(will_continue));
    clif_status_call(
        builder,
        module,
        poll,
        &[
            runtime,
            context,
            frame_out,
            map,
            null,
            null,
            work,
            continuation,
            out_interrupt,
        ],
    );

    let count = builder
        .ins()
        .load(types::I64, MemFlagsData::new(), poll_count, 0);
    let next_count = builder.ins().iadd_imm_s(count, 1);
    builder
        .ins()
        .store(MemFlagsData::new(), next_count, poll_count, 0);
    let interruption = builder
        .ins()
        .load(types::I32, MemFlagsData::new(), out_interrupt, 0);
    let uninterrupted = builder.ins().icmp_imm_u(IntCC::Equal, interruption, 0);
    let success = builder.create_block();
    builder.ins().brif(
        uninterrupted,
        success,
        &[],
        cleanup,
        &[BlockArg::Value(current)],
    );
    builder.switch_to_block(success);
}

fn emit_clif_loop(module: &mut ObjectModule, plan: &NativeExecutionCodegenPlan) -> Result<()> {
    let mut signature = module.make_signature();
    for ty in [
        types::I64,
        types::I64,
        types::I64,
        types::I64,
        types::F64,
        types::F64,
        types::F64,
        types::I64,
        types::I64,
        types::I64,
    ] {
        signature.params.push(AbiParam::new(ty));
    }
    signature.returns.push(AbiParam::new(types::I32));
    let function_id = module.declare_function(ENTRY_SYMBOL, Linkage::Export, &signature)?;
    let enter = clif_import(
        module,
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
    let poll = clif_import(
        module,
        "ogma_native_frame_poll",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I64,
        ],
    )?;
    let leave = clif_import(
        module,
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
        let loop_block = builder.create_block();
        let body_block = builder.create_block();
        let body_edge = builder.create_block();
        let exit_edge = builder.create_block();
        let exit_block = builder.create_block();
        let cleanup_block = builder.create_block();
        let leave_block = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        let current_loop = builder.append_block_param(loop_block, types::F64);
        let current_body = builder.append_block_param(body_block, types::F64);
        let current_exit = builder.append_block_param(exit_block, types::F64);
        let current_cleanup = builder.append_block_param(cleanup_block, types::F64);
        let _leave_value = builder.append_block_param(leave_block, types::F64);
        builder.switch_to_block(entry);
        let args = builder.block_params(entry).to_vec();
        let runtime = args[0];
        let context_handle = args[1];
        let descriptor = args[2];
        let frame_out = args[3];
        let start = args[4];
        let limit = args[5];
        let step = args[6];
        let out_value = args[7];
        let out_interrupt = args[8];
        let poll_count = args[9];

        let entry_map = builder.ins().iconst(types::I32, i64::from(plan.entry));
        let zero = builder.ins().iconst(types::I64, 0);
        clif_status_call(
            &mut builder,
            module,
            enter,
            &[
                runtime,
                context_handle,
                descriptor,
                entry_map,
                zero,
                zero,
                frame_out,
            ],
        );
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            cleanup_block,
            start,
            plan.entry,
            0,
            true,
        );
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            cleanup_block,
            start,
            plan.entry_to_loop,
            1,
            true,
        );
        builder.ins().jump(loop_block, &[BlockArg::Value(start)]);

        builder.switch_to_block(loop_block);
        let current = current_loop;
        let equal = builder.ins().fcmp(FloatCC::Equal, current, limit);
        // NumberEqual is pure and cannot change the managed root set, so the
        // BlockEntry map remains exact after this one completed Core IR op.
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            cleanup_block,
            current,
            plan.loop_header,
            1,
            true,
        );
        builder.ins().brif(equal, exit_edge, &[], body_edge, &[]);

        builder.switch_to_block(body_edge);
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            cleanup_block,
            current,
            plan.loop_to_body,
            1,
            true,
        );
        builder.ins().jump(body_block, &[BlockArg::Value(current)]);

        builder.switch_to_block(exit_edge);
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            cleanup_block,
            current,
            plan.loop_to_exit,
            1,
            true,
        );
        builder.ins().jump(exit_block, &[BlockArg::Value(current)]);

        builder.switch_to_block(body_block);
        let added = builder.ins().fadd(current_body, step);
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            cleanup_block,
            added,
            plan.increment_after,
            1,
            true,
        );
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            cleanup_block,
            added,
            plan.conversion_after,
            1,
            true,
        );
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            cleanup_block,
            added,
            plan.body_to_loop,
            1,
            true,
        );
        builder.ins().jump(loop_block, &[BlockArg::Value(added)]);

        builder.switch_to_block(exit_block);
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            cleanup_block,
            current_exit,
            plan.function_return,
            1,
            false,
        );
        builder
            .ins()
            .jump(cleanup_block, &[BlockArg::Value(current_exit)]);

        builder.switch_to_block(cleanup_block);
        // Transfer the result before publishing the final cleanup map.
        builder
            .ins()
            .store(MemFlagsData::new(), current_cleanup, out_value, 0);
        clif_poll(
            &mut builder,
            module,
            poll,
            runtime,
            context_handle,
            frame_out,
            out_interrupt,
            poll_count,
            leave_block,
            current_cleanup,
            plan.cleanup,
            0,
            false,
        );
        builder
            .ins()
            .jump(leave_block, &[BlockArg::Value(current_cleanup)]);

        builder.switch_to_block(leave_block);
        clif_status_call(
            &mut builder,
            module,
            leave,
            &[runtime, context_handle, frame_out],
        );
        let success = builder.ins().iconst(types::I32, 0);
        builder.ins().return_(&[success]);
        builder.seal_all_blocks();
        builder.finalize(module.target_config());
    }
    module.define_function(function_id, &mut context)?;
    module.clear_context(&mut context);
    Ok(())
}

fn emit_clif_baseline(module: &mut ObjectModule) -> Result<()> {
    let mut signature = module.make_signature();
    signature.params.extend(
        [types::F64, types::F64, types::F64, types::I64]
            .into_iter()
            .map(AbiParam::new),
    );
    signature.returns.push(AbiParam::new(types::I32));
    let function_id = module.declare_function(BASELINE_SYMBOL, Linkage::Export, &signature)?;
    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, function_id.as_u32());
    context.func.signature = signature;
    let mut builder_context = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry = builder.create_block();
        let loop_block = builder.create_block();
        let body_block = builder.create_block();
        let exit_block = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        let loop_current = builder.append_block_param(loop_block, types::F64);
        let body_current = builder.append_block_param(body_block, types::F64);
        let exit_current = builder.append_block_param(exit_block, types::F64);
        builder.switch_to_block(entry);
        let args = builder.block_params(entry).to_vec();
        let start = args[0];
        let limit = args[1];
        let step = args[2];
        let out_value = args[3];
        builder.ins().jump(loop_block, &[BlockArg::Value(start)]);
        builder.switch_to_block(loop_block);
        let done = builder.ins().fcmp(FloatCC::Equal, loop_current, limit);
        builder.ins().brif(
            done,
            exit_block,
            &[BlockArg::Value(loop_current)],
            body_block,
            &[BlockArg::Value(loop_current)],
        );
        builder.switch_to_block(body_block);
        let next = builder.ins().fadd(body_current, step);
        builder.ins().jump(loop_block, &[BlockArg::Value(next)]);
        builder.switch_to_block(exit_block);
        builder
            .ins()
            .store(MemFlagsData::new(), exit_current, out_value, 0);
        let success = builder.ins().iconst(types::I32, 0);
        builder.ins().return_(&[success]);
        builder.seal_all_blocks();
        builder.finalize(module.target_config());
    }
    module.define_function(function_id, &mut context)?;
    module.clear_context(&mut context);
    Ok(())
}

/// Emit the verified Core IR loop plus an equivalent unpolled timing baseline.
pub fn emit_cranelift(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_codegen_plan(function)?;
    let metadata_bytes = metadata_bytes(&plan);
    let mut flags = settings::builder();
    flags.set("opt_level", "speed")?;
    flags.set("is_pic", "true")?;
    let isa = cranelift_native::builder()
        .map_err(|error| anyhow::anyhow!(error))?
        .finish(settings::Flags::new(flags))?;
    let mut module = ObjectModule::new(ObjectBuilder::new(
        isa,
        "ogma-67-native-execution-polls",
        default_libcall_names(),
    )?);
    emit_clif_loop(&mut module, &plan)?;
    emit_clif_baseline(&mut module)?;
    let metadata = module.declare_data(METADATA_SYMBOL, Linkage::Export, true, false)?;
    let mut description = DataDescription::new();
    description.define(metadata_bytes.into_boxed_slice());
    description.set_align(8);
    module.define_data(metadata, &description)?;
    fs::write(path, module.finish().emit()?)
        .with_context(|| format!("write Cranelift OGM-67 object {}", path.display()))?;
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

fn llvm_call_status<'ctx>(
    builder: &inkwell::builder::Builder<'ctx>,
    context: &'ctx Context,
    function: inkwell::values::FunctionValue<'ctx>,
    arguments: &[BasicMetadataValueEnum<'ctx>],
    name: &str,
) -> Result<()> {
    let value = builder
        .build_call(function, arguments, name)?
        .try_as_basic_value()
        .basic()
        .ok_or_else(|| anyhow::anyhow!("LLVM helper {name} returned no status"))?
        .into_int_value();
    let caller = builder
        .get_insert_block()
        .and_then(|block| block.get_parent())
        .context("LLVM helper call has no containing function")?;
    let success = context.append_basic_block(caller, &format!("{name}_success"));
    let failure = context.append_basic_block(caller, &format!("{name}_failure"));
    let ok = builder.build_int_compare(
        IntPredicate::EQ,
        value,
        value.get_type().const_zero(),
        &format!("{name}_ok"),
    )?;
    builder.build_conditional_branch(ok, success, failure)?;
    builder.position_at_end(failure);
    builder.build_return(Some(&value))?;
    builder.position_at_end(success);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn llvm_poll<'ctx>(
    builder: &inkwell::builder::Builder<'ctx>,
    context: &'ctx Context,
    function: inkwell::values::FunctionValue<'ctx>,
    runtime: inkwell::values::PointerValue<'ctx>,
    context_handle: inkwell::values::PointerValue<'ctx>,
    frame_out: inkwell::values::PointerValue<'ctx>,
    out_interrupt: inkwell::values::PointerValue<'ctx>,
    poll_count: inkwell::values::PointerValue<'ctx>,
    cleanup: inkwell::basic_block::BasicBlock<'ctx>,
    map_id: u32,
    completed: u64,
    will_continue: bool,
) -> Result<()> {
    let i32_ty = context.i32_type();
    let i64_ty = context.i64_type();
    let zero_ptr = context.ptr_type(AddressSpace::default()).const_null();
    let args = [
        runtime.into(),
        context_handle.into(),
        frame_out.into(),
        i32_ty.const_int(u64::from(map_id), false).into(),
        zero_ptr.into(),
        i64_ty.const_zero().into(),
        i64_ty.const_int(completed, false).into(),
        i32_ty.const_int(u64::from(will_continue), false).into(),
        out_interrupt.into(),
    ];
    llvm_call_status(builder, context, function, &args, "native_poll")?;
    let old_count = builder
        .build_load(i64_ty, poll_count, "old_poll_count")?
        .into_int_value();
    let next_count =
        builder.build_int_add(old_count, i64_ty.const_int(1, false), "next_poll_count")?;
    builder.build_store(poll_count, next_count)?;
    let interrupted = builder
        .build_load(i32_ty, out_interrupt, "native_interruption")?
        .into_int_value();
    let uninterrupted = builder.build_int_compare(
        IntPredicate::EQ,
        interrupted,
        i32_ty.const_zero(),
        "native_uninterrupted",
    )?;
    let caller = builder
        .get_insert_block()
        .and_then(|block| block.get_parent())
        .context("native poll has no containing function")?;
    let success = context.append_basic_block(caller, "native_poll_continue");
    builder.build_conditional_branch(uninterrupted, success, cleanup)?;
    builder.position_at_end(success);
    Ok(())
}

fn emit_llvm_baseline<'ctx>(
    context: &'ctx Context,
    module: &inkwell::module::Module<'ctx>,
) -> Result<()> {
    let f64_ty = context.f64_type();
    let ptr_ty = context.ptr_type(AddressSpace::default());
    let function_type = context.i32_type().fn_type(
        &[f64_ty.into(), f64_ty.into(), f64_ty.into(), ptr_ty.into()],
        false,
    );
    let function = module.add_function(BASELINE_SYMBOL, function_type, Some(LlvmLinkage::External));
    let entry = context.append_basic_block(function, "entry");
    let loop_block = context.append_basic_block(function, "loop");
    let body = context.append_basic_block(function, "body");
    let exit = context.append_basic_block(function, "exit");
    let builder = context.create_builder();
    builder.position_at_end(entry);
    let start = function.get_nth_param(0).unwrap().into_float_value();
    let limit = function.get_nth_param(1).unwrap().into_float_value();
    let step = function.get_nth_param(2).unwrap().into_float_value();
    let out_value = function.get_nth_param(3).unwrap().into_pointer_value();
    let current = builder.build_alloca(f64_ty, "current")?;
    builder.build_store(current, start)?;
    builder.build_unconditional_branch(loop_block)?;
    builder.position_at_end(loop_block);
    let loop_value = builder
        .build_load(f64_ty, current, "loop_current")?
        .into_float_value();
    let done = builder.build_float_compare(FloatPredicate::OEQ, loop_value, limit, "done")?;
    builder.build_conditional_branch(done, exit, body)?;
    builder.position_at_end(body);
    let body_value = builder
        .build_load(f64_ty, current, "body_current")?
        .into_float_value();
    let next = builder.build_float_add(body_value, step, "next_current")?;
    builder.build_store(current, next)?;
    builder.build_unconditional_branch(loop_block)?;
    builder.position_at_end(exit);
    let result = builder.build_load(f64_ty, current, "result")?;
    builder.build_store(out_value, result)?;
    builder.build_return(Some(&context.i32_type().const_zero()))?;
    Ok(())
}

/// Emit LLVM code from the same verified Core IR loop and exact root-map plan.
pub fn emit_llvm(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_codegen_plan(function)?;
    let metadata_bytes = metadata_bytes(&plan);
    Target::initialize_all(&InitializationConfig::default());
    let triple = TargetMachine::get_default_triple();
    let target =
        Target::from_triple(&triple).map_err(|error| anyhow::anyhow!(error.to_string()))?;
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
    let module = context.create_module("ogma_ogm67_native_execution");
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    let i32_ty = context.i32_type();
    let i64_ty = context.i64_type();
    let f64_ty = context.f64_type();
    let ptr_ty = context.ptr_type(AddressSpace::default());
    let function_type = i32_ty.fn_type(
        &[
            ptr_ty.into(),
            ptr_ty.into(),
            ptr_ty.into(),
            ptr_ty.into(),
            f64_ty.into(),
            f64_ty.into(),
            f64_ty.into(),
            ptr_ty.into(),
            ptr_ty.into(),
            ptr_ty.into(),
        ],
        false,
    );
    let function = module.add_function(ENTRY_SYMBOL, function_type, Some(LlvmLinkage::External));
    let enter = module.add_function(
        "ogma_native_frame_enter",
        llvm_helper_type(
            &context,
            &[
                ptr_ty.into(),
                ptr_ty.into(),
                ptr_ty.into(),
                i32_ty.into(),
                ptr_ty.into(),
                i64_ty.into(),
                ptr_ty.into(),
            ],
        ),
        Some(LlvmLinkage::External),
    );
    let poll = module.add_function(
        "ogma_native_frame_poll",
        llvm_helper_type(
            &context,
            &[
                ptr_ty.into(),
                ptr_ty.into(),
                ptr_ty.into(),
                i32_ty.into(),
                ptr_ty.into(),
                i64_ty.into(),
                i64_ty.into(),
                i32_ty.into(),
                ptr_ty.into(),
            ],
        ),
        Some(LlvmLinkage::External),
    );
    let leave = module.add_function(
        "ogma_native_frame_leave",
        llvm_helper_type(&context, &[ptr_ty.into(), ptr_ty.into(), ptr_ty.into()]),
        Some(LlvmLinkage::External),
    );

    let entry = context.append_basic_block(function, "entry");
    let loop_block = context.append_basic_block(function, "loop");
    let body_edge = context.append_basic_block(function, "loop_to_body");
    let exit_edge = context.append_basic_block(function, "loop_to_exit");
    let body = context.append_basic_block(function, "body");
    let exit = context.append_basic_block(function, "exit");
    let cleanup = context.append_basic_block(function, "cleanup");
    let leave_block = context.append_basic_block(function, "leave");
    let builder = context.create_builder();
    builder.position_at_end(entry);
    let runtime = function.get_nth_param(0).unwrap().into_pointer_value();
    let context_handle = function.get_nth_param(1).unwrap().into_pointer_value();
    let descriptor = function.get_nth_param(2).unwrap().into_pointer_value();
    let frame_out = function.get_nth_param(3).unwrap().into_pointer_value();
    let start = function.get_nth_param(4).unwrap().into_float_value();
    let limit = function.get_nth_param(5).unwrap().into_float_value();
    let step = function.get_nth_param(6).unwrap().into_float_value();
    let out_value = function.get_nth_param(7).unwrap().into_pointer_value();
    let out_interrupt = function.get_nth_param(8).unwrap().into_pointer_value();
    let poll_count = function.get_nth_param(9).unwrap().into_pointer_value();
    let current = builder.build_alloca(f64_ty, "current")?;
    builder.build_store(current, start)?;
    let null = ptr_ty.const_null();
    let entry_args = [
        runtime.into(),
        context_handle.into(),
        descriptor.into(),
        i32_ty.const_int(u64::from(plan.entry), false).into(),
        null.into(),
        i64_ty.const_zero().into(),
        frame_out.into(),
    ];
    llvm_call_status(&builder, &context, enter, &entry_args, "native_frame_enter")?;
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        cleanup,
        plan.entry,
        0,
        true,
    )?;
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        cleanup,
        plan.entry_to_loop,
        1,
        true,
    )?;
    builder.build_unconditional_branch(loop_block)?;

    builder.position_at_end(loop_block);
    let loop_value = builder
        .build_load(f64_ty, current, "loop_current")?
        .into_float_value();
    let equal = builder.build_float_compare(FloatPredicate::OEQ, loop_value, limit, "done")?;
    // NumberEqual is pure and cannot change the managed root set, so the
    // BlockEntry map remains exact after this one completed Core IR op.
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        cleanup,
        plan.loop_header,
        1,
        true,
    )?;
    builder.build_conditional_branch(equal, exit_edge, body_edge)?;

    builder.position_at_end(body_edge);
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        cleanup,
        plan.loop_to_body,
        1,
        true,
    )?;
    builder.build_unconditional_branch(body)?;

    builder.position_at_end(exit_edge);
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        cleanup,
        plan.loop_to_exit,
        1,
        true,
    )?;
    builder.build_unconditional_branch(exit)?;

    builder.position_at_end(body);
    let body_value = builder
        .build_load(f64_ty, current, "body_current")?
        .into_float_value();
    let added = builder.build_float_add(body_value, step, "incremented")?;
    builder.build_store(current, added)?;
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        cleanup,
        plan.increment_after,
        1,
        true,
    )?;
    // ToNumber(Number) is a logical Core IR operation proven to be identity.
    // It still consumes one work unit even though no machine instruction is emitted.
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        cleanup,
        plan.conversion_after,
        1,
        true,
    )?;
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        cleanup,
        plan.body_to_loop,
        1,
        true,
    )?;
    builder.build_unconditional_branch(loop_block)?;

    builder.position_at_end(exit);
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        cleanup,
        plan.function_return,
        1,
        false,
    )?;
    builder.build_unconditional_branch(cleanup)?;

    builder.position_at_end(cleanup);
    // Transfer the result before publishing the final cleanup map.
    let result = builder.build_load(f64_ty, current, "result")?;
    builder.build_store(out_value, result)?;
    llvm_poll(
        &builder,
        &context,
        poll,
        runtime,
        context_handle,
        frame_out,
        out_interrupt,
        poll_count,
        leave_block,
        plan.cleanup,
        0,
        false,
    )?;
    builder.build_unconditional_branch(leave_block)?;

    builder.position_at_end(leave_block);
    let leave_args = [runtime.into(), context_handle.into(), frame_out.into()];
    llvm_call_status(&builder, &context, leave, &leave_args, "native_frame_leave")?;
    builder.build_return(Some(&i32_ty.const_zero()))?;

    emit_llvm_baseline(&context, &module)?;
    let metadata_global = module.add_global(
        context.i8_type().array_type(metadata_bytes.len() as u32),
        None,
        METADATA_SYMBOL,
    );
    metadata_global.set_linkage(LlvmLinkage::External);
    metadata_global.set_initializer(
        &context.i8_type().const_array(
            &metadata_bytes
                .iter()
                .map(|byte| context.i8_type().const_int(u64::from(*byte), false))
                .collect::<Vec<_>>(),
        ),
    );
    metadata_global.set_constant(true);
    module
        .verify()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    machine
        .write_to_file(&module, FileType::Object, path)
        .with_context(|| format!("write LLVM OGM-67 object {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_ir_lowering::{LoweringDecision, NativeFunction, lower_function};
    use anyhow::Result;
    use ogma_core_ir::parse_and_verify;

    fn lower_numeric_loop_fixture() -> Result<NativeFunction> {
        let document = parse_and_verify(include_str!(
            "../../../tests/core-ir/fixtures/positive-loop-carried-values.json"
        ))
        .map_err(|diagnostics| {
            anyhow::anyhow!("invalid canonical numeric loop fixture: {diagnostics:?}")
        })?;
        match lower_function(&document)? {
            LoweringDecision::Native { function } => Ok(*function),
            LoweringDecision::PortableFallback { reasons } => {
                anyhow::bail!("numeric loop fixture unexpectedly fell back: {reasons:?}")
            }
        }
    }

    #[test]
    fn canonical_loop_uses_exact_entry_instruction_edge_return_and_cleanup_maps() -> Result<()> {
        let function = lower_numeric_loop_fixture()?;
        let plan = build_codegen_plan(&function)?;

        assert_ne!(plan.function_id, 0);
        let ids = [
            plan.entry,
            plan.entry_to_loop,
            plan.loop_header,
            plan.loop_to_body,
            plan.increment_after,
            plan.conversion_after,
            plan.body_to_loop,
            plan.loop_to_exit,
            plan.function_return,
            plan.cleanup,
        ];
        let unique = ids.into_iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            unique.len(),
            ids.len(),
            "poll/cleanup map IDs must be unique"
        );
        let conversion_after = function
            .gc_frame
            .safepoint(plan.conversion_after)
            .expect("scalarized conversion must get an explicit post-operation map");
        let body_edge = function
            .gc_frame
            .safepoint(plan.body_to_loop)
            .expect("body edge map must exist");
        assert_eq!(conversion_after.live_values, body_edge.live_values);
        assert_eq!(conversion_after.live_slots, body_edge.live_slots);
        assert!(conversion_after.edge_transfers.is_empty());

        assert_ne!(
            plan.body_to_loop, plan.loop_header,
            "back-edge and block-entry maps are distinct"
        );

        Ok(())
    }

    #[test]
    fn execution_metadata_is_stable_versioned_and_contains_all_exact_maps() -> Result<()> {
        let function = lower_numeric_loop_fixture()?;
        let plan = build_codegen_plan(&function)?;
        let bytes = metadata_bytes(&plan);

        assert_eq!(bytes.len(), 80);
        assert_eq!(&bytes[0..8], b"OGM67EX1");
        assert_eq!(u32::from_le_bytes(bytes[8..12].try_into()?), 80);
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into()?), 1);
        assert_eq!(
            u64::from_le_bytes(bytes[16..24].try_into()?),
            plan.function_id
        );
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into()?), 0);
        assert_eq!(u32::from_le_bytes(bytes[28..32].try_into()?), 1);
        assert_eq!(
            u32::from_le_bytes(bytes[32..36].try_into()?),
            MAX_WORK_UNITS_PER_POLL
        );
        assert_eq!(
            MAX_WORK_UNITS_PER_POLL, 1,
            "each generated Core IR operation and CFG edge is polled separately"
        );

        assert_eq!(u32::from_le_bytes(bytes[76..80].try_into()?), 0);

        let (encoded_id_chunks, remainder) = bytes[36..76].as_chunks::<4>();
        assert!(
            remainder.is_empty(),
            "metadata ends on a complete safepoint ID"
        );
        let encoded_ids = encoded_id_chunks
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect::<Vec<_>>();
        assert_eq!(
            encoded_ids,
            vec![
                plan.entry,
                plan.entry_to_loop,
                plan.loop_header,
                plan.loop_to_body,
                plan.increment_after,
                plan.conversion_after,
                plan.body_to_loop,
                plan.loop_to_exit,
                plan.function_return,
                plan.cleanup,
            ]
        );
        assert_eq!(
            metadata_bytes(&plan),
            bytes,
            "metadata emission must be deterministic"
        );

        Ok(())
    }
}
