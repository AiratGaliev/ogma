//! Experimental Cranelift candidate compilation from verified Ogma Core IR.
//!
//! This opt-in proof profile is not a selected production backend. It intentionally accepts
//! only bounded pure Number/F64
//! functions. Everything else is reported as a portable fallback decision.
#![deny(missing_docs)]

use anyhow::{Context as _, Result, ensure};
use ogma_core_ir::{Effects, FunctionDocument};
use std::path::Path;

#[allow(missing_docs)]
pub mod core_ir_lowering;

/// Maximum number of compiler-accounted Core IR work units in a single synchronous native call.
pub const MAX_NATIVE_WORK_UNITS: u32 = 64;

/// Calling convention identifier persisted in hybrid manifests.
pub const NATIVE_CALLING_CONVENTION: &str = "C";

/// Versioned native entry signature for this initial profile.
pub const NATIVE_F64_SIGNATURE_PREFIX: &str = "ogma.native-f64";
/// Version of the native F64 entry ABI.
pub const NATIVE_F64_SIGNATURE_VERSION: u32 = 1;

/// Native object emitted for one verified function, with its matching portable OGMB fallback retained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeObject {
    /// Core IR function ID.
    pub function_id: String,
    /// Function name.
    pub function_name: String,
    /// Linker-visible symbol.
    pub symbol: String,
    /// Object identifier used by the hybrid manifest.
    pub object_id: String,
    /// Safe manifest-relative object path.
    pub relative_path: String,
    /// Exact relocatable object bytes.
    pub bytes: Vec<u8>,
    /// Number of F64 function parameters.
    pub argument_count: usize,
    /// Compiler-accounted logical work units charged to the shared Runtime.
    pub work_units: u32,
    /// Versioned C ABI signature.
    pub signature: String,
    /// Exact native object file byte count.
    pub object_size_bytes: u64,
    /// Native code generation wall time in nanoseconds (diagnostic only).
    pub compile_time_ns: u64,
}

/// Explicit experimental candidate decision. Unsupported functions keep their original OGMB artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeCompilationDecision {
    /// A bounded pure F64 function was verified and emitted.
    Native(NativeObject),
    /// The function must remain on the portable interpreter path.
    PortableFallback {
        /// Stable fail-closed diagnostics from OGM-63 or the candidate profile gate.
        reasons: Vec<String>,
    },
}

/// Compile one verified Core IR function into a Cranelift PIC object, or return explicit fallback.
///
/// The native profile accepts only non-capturing, pure F64-to-F64 functions with no
/// GC roots, calls, allocations, throws, suspension, host callbacks or CFG back-edges.
/// It also caps worst-case logical work at one Runtime polling interval.
pub fn compile_function(
    document: &FunctionDocument,
    output_directory: &Path,
) -> Result<NativeCompilationDecision> {
    let lowered = core_ir_lowering::lower_function(document)?;
    let function = match lowered {
        core_ir_lowering::LoweringDecision::Native { function } => *function,
        core_ir_lowering::LoweringDecision::PortableFallback { reasons } => {
            return Ok(NativeCompilationDecision::PortableFallback {
                reasons: reasons.into_iter().map(|reason| reason.code).collect(),
            });
        }
    };

    let mut reasons = Vec::new();
    if function.parameters.len() > 16 {
        reasons.push("native.production_arity_exceeds_host_abi".to_owned());
    }
    if function.return_type != core_ir_lowering::NativeType::F64 {
        reasons.push("native.production_return_not_f64".to_owned());
    }
    if function
        .parameters
        .iter()
        .any(|value| value.value_type != core_ir_lowering::NativeType::F64)
    {
        reasons.push("native.production_entry_not_all_f64".to_owned());
    }
    if !document.function.captures.is_empty()
        || document
            .function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .any(|instruction| {
                instruction.effects != Effects::default() || instruction.exception.is_some()
            })
    {
        reasons.push("native.production_effectful_or_capturing_function".to_owned());
    }
    if function.gc_frame.root_slot_count != 0 {
        reasons.push("native.production_gc_roots_not_supported_in_f64_profile".to_owned());
    }
    if function.blocks.iter().any(|block| {
        block.instructions.iter().any(|instruction| {
            matches!(
                instruction.operation,
                core_ir_lowering::NativeOperation::ObjectCreate
            ) || !matches!(
                instruction.result_type,
                core_ir_lowering::NativeType::F64 | core_ir_lowering::NativeType::I1
            )
        })
    }) {
        reasons.push("native.production_managed_or_non_scalar_value".to_owned());
    }

    let block_order = function
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| (block.id.as_str(), index))
        .collect::<std::collections::HashMap<_, _>>();
    for (index, block) in function.blocks.iter().enumerate() {
        let targets: Vec<&str> = match &block.terminator {
            core_ir_lowering::NativeTerminator::Jump { target, .. } => vec![target],
            core_ir_lowering::NativeTerminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                vec![then_target, else_target]
            }
            core_ir_lowering::NativeTerminator::Return { .. }
            | core_ir_lowering::NativeTerminator::Unreachable { .. } => Vec::new(),
        };
        if targets.iter().any(|target| {
            block_order
                .get(target)
                .is_none_or(|target_index| *target_index <= index)
        }) {
            reasons.push("native.production_loop_or_non_topological_cfg".to_owned());
            break;
        }
    }

    let work_units = function.blocks.iter().try_fold(0_u32, |total, block| {
        let block_work = u32::try_from(block.instructions.len())
            .ok()?
            .checked_add(1)?;
        total.checked_add(block_work)
    });
    let Some(work_units) = work_units else {
        reasons.push("native.production_work_unit_overflow".to_owned());
        return Ok(NativeCompilationDecision::PortableFallback { reasons });
    };
    if work_units == 0 || work_units > MAX_NATIVE_WORK_UNITS {
        reasons.push("native.production_work_exceeds_poll_window".to_owned());
    }

    if !reasons.is_empty() {
        return Ok(NativeCompilationDecision::PortableFallback { reasons });
    }

    core_ir_lowering::verify_native_function(&function)
        .context("experimental Cranelift candidate plan verification failed")?;
    std::fs::create_dir_all(output_directory).with_context(|| {
        format!(
            "create native object output directory {}",
            output_directory.display()
        )
    })?;
    let symbol = function.symbol.clone();
    let object_id = stable_id(&document.function.id);
    let file_name = format!("{object_id}.o");
    let path = output_directory.join(&file_name);
    let compile_time_ns = core_ir_lowering::compile_cranelift(&function, &path)
        .context("compile verified Core IR function with Cranelift")?;
    let bytes = std::fs::read(&path)
        .with_context(|| format!("read emitted Cranelift object {}", path.display()))?;
    ensure!(
        !bytes.is_empty(),
        "Cranelift emitted an empty native object"
    );
    let object_size_bytes = u64::try_from(bytes.len()).context("native object size exceeds u64")?;
    let relative_path = format!("native/{file_name}");
    let signature = native_f64_signature(function.parameters.len(), work_units);

    Ok(NativeCompilationDecision::Native(NativeObject {
        function_id: document.function.id.clone(),
        function_name: document.function.name.clone(),
        symbol,
        object_id,
        relative_path,
        bytes,
        argument_count: function.parameters.len(),
        work_units,
        signature,
        object_size_bytes,
        compile_time_ns,
    }))
}

fn native_f64_signature(argument_count: usize, work_units: u32) -> String {
    format!(
        "{NATIVE_F64_SIGNATURE_PREFIX}:args={argument_count}:return=f64:work={work_units}.v{NATIVE_F64_SIGNATURE_VERSION}"
    )
}

fn stable_id(value: &str) -> String {
    // Fixed FNV-1a-64 identifier; unlike DefaultHasher this is reproducible across processes.
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod signature_tests {
    use super::*;

    #[test]
    fn native_f64_entry_signature_uses_the_versioned_ogm68_suffix() {
        let signature = native_f64_signature(3, 17);
        assert_eq!(signature, "ogma.native-f64:args=3:return=f64:work=17.v1");
        assert!(signature.ends_with(".v1"));
    }
}
