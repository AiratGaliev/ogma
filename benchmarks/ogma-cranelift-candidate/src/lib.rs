//! Experimental Cranelift candidate compilation from verified Ogma Core IR.
//!
//! This opt-in proof profile is not a selected production backend. It intentionally accepts
//! only bounded pure Number/F64
//! functions. Everything else is reported as a portable fallback decision.
#![deny(missing_docs)]

use anyhow::{Context as _, Result, ensure};
use ogma_core_ir::FunctionDocument;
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

enum CandidateFunctionPlan {
    Native {
        function: Box<core_ir_lowering::NativeFunction>,
        work_units: u32,
    },
    PortableFallback {
        reasons: Vec<String>,
    },
}

/// Production-candidate admission result without emitting or writing an object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeFunctionEligibility {
    /// The shared Cranelift application candidate accepts this bounded native profile.
    Native {
        /// Conservative logical work units charged by the Runtime after the call.
        work_units: u32,
    },
    /// The function must remain on the portable interpreter path.
    PortableFallback {
        /// Stable fail-closed diagnostics from Core IR lowering or the application profile gate.
        reasons: Vec<String>,
    },
}

fn candidate_function_plan(document: &FunctionDocument) -> Result<CandidateFunctionPlan> {
    let lowered = core_ir_lowering::lower_function(document)?;
    let function = match lowered {
        core_ir_lowering::LoweringDecision::Native { function } => *function,
        core_ir_lowering::LoweringDecision::PortableFallback { reasons } => {
            return Ok(CandidateFunctionPlan::PortableFallback {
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
    // Core IR operation effects are conservative. The shared lowerer/verifier may
    // remove them only with an operation-specific proof. Admit those proven scalar
    // fast paths, but keep Runtime-backed effects (for example, object allocation),
    // unhandled exception flow and captures on the portable path until this candidate
    // has the corresponding Runtime ABI and root protocol.
    let unresolved_runtime_effects = function.blocks.iter().any(|block| {
        block.instructions.iter().any(|instruction| {
            (instruction.effects.is_effectful() && instruction.elided_effects.is_empty())
                || (instruction.exception.is_some() && !instruction.exception_flow_elided)
        })
    });
    if unresolved_runtime_effects || !document.function.captures.is_empty() {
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

    // This candidate has no in-loop safepoint emitter. Any back-edge, or any
    // non-topological transfer that could invalidate the static instruction bound,
    // must stay on the verified portable path.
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
            } => vec![then_target, else_target],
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
        return Ok(CandidateFunctionPlan::PortableFallback { reasons });
    };
    if work_units == 0 || work_units > MAX_NATIVE_WORK_UNITS {
        reasons.push("native.production_work_exceeds_poll_window".to_owned());
    }

    if !reasons.is_empty() {
        return Ok(CandidateFunctionPlan::PortableFallback { reasons });
    }

    core_ir_lowering::verify_native_function(&function)
        .context("experimental Cranelift candidate plan verification failed")?;
    Ok(CandidateFunctionPlan::Native {
        function: Box::new(function),
        work_units,
    })
}

/// Assess whether a verified function is accepted by the application Cranelift candidate.
///
/// This is the same admission gate used by the object compiler. It performs no
/// code generation, creates no output directory, and does not promote Cranelift
/// to the production backend.
pub fn assess_function(document: &FunctionDocument) -> Result<NativeFunctionEligibility> {
    Ok(match candidate_function_plan(document)? {
        CandidateFunctionPlan::Native { work_units, .. } => {
            NativeFunctionEligibility::Native { work_units }
        }
        CandidateFunctionPlan::PortableFallback { reasons } => {
            NativeFunctionEligibility::PortableFallback { reasons }
        }
    })
}

/// Compile one verified Core IR function into a Cranelift PIC object, or return explicit fallback.
///
/// The native profile accepts only non-capturing, verifier-proven F64-to-F64
/// functions with no GC roots, unresolved Runtime effects, suspension, host
/// callbacks or CFG back-edges. Conservative Core IR effects may be eliminated
/// only by an operation-specific proof validated by the shared native-plan verifier.
/// The profile also caps worst-case logical work at one Runtime polling interval.
pub fn compile_function(
    document: &FunctionDocument,
    output_directory: &Path,
) -> Result<NativeCompilationDecision> {
    let (function, work_units) = match candidate_function_plan(document)? {
        CandidateFunctionPlan::Native {
            function,
            work_units,
        } => (*function, work_units),
        CandidateFunctionPlan::PortableFallback { reasons } => {
            return Ok(NativeCompilationDecision::PortableFallback { reasons });
        }
    };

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
// These tests protect the boundary between a statically bounded native call and a
// loop that needs generated safepoint polls. The latter must remain portable until
// the candidate emitter can attach OGM-67 polling metadata to every back-edge.
#[cfg(test)]
mod bounded_work_tests {
    use super::*;
    use ogma_core_ir::parse_and_verify;

    #[test]
    fn canonical_numeric_loop_fails_closed_before_native_object_emission() {
        let document = parse_and_verify(include_str!(
            "../../../tests/core-ir/fixtures/positive-loop-carried-values.json"
        ))
        .expect("canonical positive loop Core IR fixture must verify");

        let output_directory = std::env::temp_dir().join(format!(
            "ogma-cranelift-loop-fallback-{}",
            std::process::id()
        ));
        if output_directory.exists() {
            std::fs::remove_dir_all(&output_directory)
                .expect("remove stale output from a previous interrupted test");
        }

        let core_ir_lowering::LoweringDecision::Native { function: lowered } =
            core_ir_lowering::lower_function(&document)
                .expect("canonical numeric loop must produce a verified Core IR native plan")
        else {
            panic!("canonical numeric loop must be lowerable before the polling policy is applied");
        };
        let arithmetic = lowered
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| {
                matches!(
                    instruction.operation,
                    core_ir_lowering::NativeOperation::Arithmetic { .. }
                )
            })
            .expect("canonical loop must contain a specialized numeric operation");
        assert!(
            arithmetic.effects.is_effectful(),
            "the fixture must exercise conservative generic Core IR effects"
        );
        assert!(
            !arithmetic.elided_effects.is_empty(),
            "the Number/F64 operation must carry the lowerer's explicit effect-elision proof"
        );
        assert!(
            arithmetic.exception_flow_elided,
            "the operation must carry the lowerer's exception-elision proof"
        );

        let eligibility =
            assess_function(&document).expect("candidate admission must return a decision");
        let NativeFunctionEligibility::PortableFallback {
            reasons: eligibility_reasons,
        } = eligibility
        else {
            panic!("the public admission API must reject a loop without in-loop polls");
        };
        assert!(
            eligibility_reasons
                .iter()
                .any(|reason| reason == "native.production_loop_or_non_topological_cfg"),
            "the public admission API must explain why the loop remains portable"
        );
        assert!(
            !eligibility_reasons
                .iter()
                .any(|reason| reason == "native.production_effectful_or_capturing_function"),
            "verified operation-specific effect elision must not be rejected by the application gate: {eligibility_reasons:?}"
        );
        let decision = compile_function(&document, &output_directory)
            .expect("loop candidate assessment must return an explicit decision");
        let NativeCompilationDecision::PortableFallback { reasons } = decision else {
            panic!("loop with no generated OGM-67 polls must remain portable");
        };
        assert!(
            reasons.contains(&"native.production_loop_or_non_topological_cfg".to_owned()),
            "loop fallback must identify the missing in-loop safepoint guarantee: {reasons:?}"
        );
        assert!(
            !output_directory.exists(),
            "a rejected loop must not leave a partially emitted native object directory"
        );
    }

    #[test]
    fn runtime_backed_object_allocation_remains_portable() {
        let document = parse_and_verify(include_str!(
            "../../../tests/core-ir/fixtures/positive-native-object-create.json"
        ))
        .expect("Runtime-backed object allocation Core IR fixture must verify");
        let core_ir_lowering::LoweringDecision::Native { function } =
            core_ir_lowering::lower_function(&document).expect(
                "object allocation must be representable as a verified Runtime-backed plan",
            )
        else {
            panic!("object allocation fixture should reach the application admission policy");
        };
        let allocation = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| {
                matches!(
                    instruction.operation,
                    core_ir_lowering::NativeOperation::ObjectCreate
                )
            })
            .expect("lowered function must retain the Runtime object allocation");
        assert!(allocation.effects.is_effectful());
        assert!(allocation.elided_effects.is_empty());
        assert!(!allocation.exception_flow_elided);

        let NativeFunctionEligibility::PortableFallback { reasons } = assess_function(&document)
            .expect("Runtime-backed allocation must fail closed in the F64-only candidate")
        else {
            panic!(
                "Runtime-backed object allocation must not be admitted to the F64-only candidate"
            );
        };
        assert!(
            reasons
                .iter()
                .any(|reason| reason == "native.production_effectful_or_capturing_function"),
            "fallback must identify unresolved Runtime effects: {reasons:?}"
        );
    }

    #[test]
    fn forward_branch_and_ssa_merge_are_admitted_and_emit_a_native_object() {
        let document = parse_and_verify(include_str!(
            "../../../tests/core-ir/fixtures/positive-ssa-branch.json"
        ))
        .expect("canonical forward-branch Core IR fixture must verify");

        let NativeFunctionEligibility::Native { work_units } =
            assess_function(&document).expect("branch candidate assessment must succeed")
        else {
            panic!("verified F64 forward-branch function must be native eligible");
        };
        assert!(work_units > 0 && work_units <= MAX_NATIVE_WORK_UNITS);

        let output_directory = std::env::temp_dir().join(format!(
            "ogma-cranelift-forward-branch-{}",
            std::process::id()
        ));
        if output_directory.exists() {
            std::fs::remove_dir_all(&output_directory)
                .expect("remove stale output from a previous interrupted test");
        }
        let NativeCompilationDecision::Native(object) =
            compile_function(&document, &output_directory)
                .expect("verified forward-branch function must compile")
        else {
            panic!("verified F64 forward-branch function unexpectedly fell back");
        };
        assert!(
            !object.bytes.is_empty(),
            "Cranelift must emit machine code for the CFG"
        );
        assert_eq!(object.work_units, work_units);
        let object_path = output_directory.join(format!("{}.o", object.object_id));
        assert!(object_path.is_file(), "Cranelift must write the CFG object");
        assert_eq!(
            std::fs::read(object_path).expect("read emitted forward-branch object"),
            object.bytes
        );
        std::fs::remove_dir_all(&output_directory)
            .expect("remove temporary forward-branch object output");
    }

    #[test]
    fn proven_numeric_effects_are_admitted_and_emit_a_native_object() {
        let document = parse_and_verify(include_str!(
            "../../../tests/core-ir/fixtures/positive-native-numeric-arithmetic.json"
        ))
        .expect("single-block numeric Core IR fixture must verify");

        let eligibility = assess_function(&document)
            .expect("candidate admission must accept verifier-proven numeric operations");
        let NativeFunctionEligibility::Native { work_units } = eligibility else {
            panic!("proven Number/F64 arithmetic must be admitted; got {eligibility:?}");
        };
        assert_eq!(
            work_units, 3,
            "two operations plus the block terminator are charged"
        );

        let output_directory = std::env::temp_dir().join(format!(
            "ogma-cranelift-proven-effect-elision-{}",
            std::process::id()
        ));
        if output_directory.exists() {
            std::fs::remove_dir_all(&output_directory)
                .expect("remove stale output from a previous interrupted test");
        }
        let NativeCompilationDecision::Native(object) =
            compile_function(&document, &output_directory)
                .expect("verified Number/F64 function must compile")
        else {
            panic!("verified Number/F64 function unexpectedly fell back");
        };
        assert!(
            !object.bytes.is_empty(),
            "Cranelift object must contain machine code"
        );
        assert_eq!(object.work_units, work_units);
        let object_path = output_directory.join(format!("{}.o", object.object_id));
        assert!(
            object_path.is_file(),
            "Cranelift must write the native object to its output directory"
        );
        assert_eq!(
            std::fs::read(object_path).expect("read the emitted Cranelift object"),
            object.bytes,
            "the returned object bytes must match the emitted file"
        );
        std::fs::remove_dir_all(&output_directory).expect("remove temporary native object output");
    }
}
