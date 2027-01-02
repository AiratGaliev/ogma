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

/// Maximum number of compiler-accounted Core IR work units between Runtime polls.
pub const MAX_NATIVE_WORK_UNITS_PER_POLL: u32 = 64;

/// Calling convention identifier persisted in hybrid manifests.
pub const NATIVE_CALLING_CONVENTION: &str = "C";

/// Versioned native entry signature for this initial profile.
pub const NATIVE_F64_SIGNATURE_PREFIX: &str = "ogma.native-f64-debug-poll";
/// Version of the native F64 entry ABI with OGM-65 safepoint identities.
pub const NATIVE_F64_SIGNATURE_VERSION: u32 = 2;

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
    /// Number of F64 function parameters (the polling ABI adds three hidden parameters).
    pub argument_count: usize,
    /// Maximum compiler-accounted logical work units between two shared Runtime polls.
    pub work_units: u32,
    /// Stable OGM-65 safepoint ID used at native function entry.
    pub entry_safepoint_id: u32,
    /// Complete sorted OGM-65 entry/CFG-edge/return safepoint ID set.
    pub safepoint_ids: Vec<u32>,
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
        polling_safepoints: core_ir_lowering::NativePollingSafepointPlan,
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
    let lowered = core_ir_lowering::lower_function_with_number_guard(document)?;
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

    // The polling-aware emitter invokes the Runtime callback after every basic
    // block before following any edge, including a loop back-edge. Bound the
    // maximum work in one block rather than incorrectly bounding the whole CFG.

    let work_units = function.blocks.iter().try_fold(0_u32, |maximum, block| {
        let block_work = u32::try_from(block.instructions.len())
            .ok()?
            .checked_add(1)?;
        Some(maximum.max(block_work))
    });
    let Some(work_units) = work_units else {
        reasons.push("native.production_work_unit_overflow".to_owned());
        return Ok(CandidateFunctionPlan::PortableFallback { reasons });
    };
    if work_units == 0 || work_units > MAX_NATIVE_WORK_UNITS_PER_POLL {
        reasons.push("native.production_block_exceeds_poll_window".to_owned());
    }

    if !reasons.is_empty() {
        return Ok(CandidateFunctionPlan::PortableFallback { reasons });
    }

    let polling_safepoints = match core_ir_lowering::native_polling_safepoint_plan(&function) {
        Ok(plan) => plan,
        Err(error) => {
            if std::env::var_os("OGMA_REPORT_NATIVE_DISPATCH_DETAILS").is_some() {
                eprintln!(
                    "OGMA_NATIVE_POLLING_PLAN_REJECT function_id={} function_name={} error={error:#}",
                    document.function.id, document.function.name,
                );
            }
            reasons.push("native.production_invalid_ogm65_polling_maps".to_owned());
            return Ok(CandidateFunctionPlan::PortableFallback { reasons });
        }
    };

    core_ir_lowering::verify_native_function(&function)
        .context("experimental Cranelift candidate plan verification failed")?;
    Ok(CandidateFunctionPlan::Native {
        function: Box::new(function),
        work_units,
        polling_safepoints,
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
/// functions with no GC roots, unresolved Runtime effects, suspension or host
/// callbacks. Conservative Core IR effects may be eliminated only by an
/// operation-specific proof validated by the shared native-plan verifier. The
/// polling-aware ABI calls the active Runtime after every block/edge and caps the
/// maximum logical work in each block at one polling interval.
pub fn compile_function(
    document: &FunctionDocument,
    output_directory: &Path,
) -> Result<NativeCompilationDecision> {
    let (function, work_units, polling_safepoints) = match candidate_function_plan(document)? {
        CandidateFunctionPlan::Native {
            function,
            work_units,
            polling_safepoints,
        } => (*function, work_units, polling_safepoints),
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
    let compile_time_ns =
        core_ir_lowering::compile_cranelift_polling(&function, &polling_safepoints, &path)
            .context(
                "compile verified Core IR function with OGM-65 safepoint-aware Runtime polling ABI",
            )?;
    let bytes = std::fs::read(&path)
        .with_context(|| format!("read emitted Cranelift object {}", path.display()))?;
    ensure!(
        !bytes.is_empty(),
        "Cranelift emitted an empty native object"
    );
    let object_size_bytes = u64::try_from(bytes.len()).context("native object size exceeds u64")?;
    let relative_path = format!("native/{file_name}");
    let signature = native_f64_signature(
        function.parameters.len(),
        work_units,
        polling_safepoints.entry_safepoint_id,
        &polling_safepoints.safepoint_ids,
    );

    Ok(NativeCompilationDecision::Native(NativeObject {
        function_id: document.function.id.clone(),
        function_name: document.function.name.clone(),
        symbol,
        object_id,
        relative_path,
        bytes,
        argument_count: function.parameters.len(),
        work_units,
        entry_safepoint_id: polling_safepoints.entry_safepoint_id,
        safepoint_ids: polling_safepoints.safepoint_ids,
        signature,
        object_size_bytes,
        compile_time_ns,
    }))
}
fn native_f64_signature(
    argument_count: usize,
    work_units: u32,
    entry_safepoint_id: u32,
    safepoint_ids: &[u32],
) -> String {
    let safepoints = safepoint_ids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{NATIVE_F64_SIGNATURE_PREFIX}:args={argument_count}:return=f64:max_poll={work_units}:entry_poll={entry_safepoint_id}:safepoints={safepoints}.v{NATIVE_F64_SIGNATURE_VERSION}"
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
        let signature = native_f64_signature(3, 17, 2, &[2, 5, 9]);
        assert_eq!(
            signature,
            "ogma.native-f64-debug-poll:args=3:return=f64:max_poll=17:entry_poll=2:safepoints=2,5,9.v2"
        );
        assert!(signature.ends_with(".v2"));
    }
}
// These tests protect the source semantics and bounded-work contract of the
// experimental candidate. Loops are admitted only when every generated CFG block
// and edge has Runtime polling metadata; unsupported operations remain portable.
#[cfg(test)]
mod bounded_work_tests {
    use super::*;
    use ogma_core_ir::{FunctionDocument, parse_and_verify};
    use ogma_frontend::{ParseRequestOptions, SourceFile, parse_typescript};
    use oxc_allocator::Allocator;

    fn compile_typescript_function(name: &str, source_text: &str) -> FunctionDocument {
        let allocator = Allocator::default();
        let uri = format!("memory:///{name}.ts");
        let source = SourceFile::new(name, uri.as_str(), None, source_text)
            .expect("valid TypeScript source");
        let parsed = parse_typescript(&allocator, &source, ParseRequestOptions::default(), false)
            .expect("TypeScript source parses");
        let module =
            ogma_compiler::compile(&parsed).expect("production TypeScript compiler emits Core IR");
        module
            .functions
            .into_iter()
            .find(|document| document.function.name == name)
            .unwrap_or_else(|| panic!("Core IR does not contain function {name}"))
    }

    #[test]
    fn pinned_brick_breaker_paddle_raw_velocity_leaf_is_native_eligible_and_emits() {
        let source_text = include_str!(
            "../../backend-codegen/sources/ogm62-brick-breaker-paddle-raw-velocity.ts"
        );
        let document = compile_typescript_function("brickBreakerPaddleRawVelocity", source_text);
        let eligibility =
            assess_function(&document).expect("Brick Breaker raw paddle velocity leaf admission");
        let NativeFunctionEligibility::Native { work_units } = eligibility else {
            panic!(
                "extracted Number/F64 paddle raw-velocity leaf must be native eligible: {eligibility:?}"
            );
        };
        assert!(work_units > 0 && work_units <= MAX_NATIVE_WORK_UNITS_PER_POLL);

        let output_directory = std::env::temp_dir().join(format!(
            "ogma-brick-breaker-paddle-velocity-{}",
            std::process::id()
        ));
        if output_directory.exists() {
            std::fs::remove_dir_all(&output_directory)
                .expect("remove stale output from a previous interrupted test");
        }
        let NativeCompilationDecision::Native(object) =
            compile_function(&document, &output_directory)
                .expect("compile extracted Brick Breaker leaf")
        else {
            panic!("extracted Brick Breaker leaf unexpectedly fell back");
        };
        assert_eq!(object.work_units, work_units);
        assert!(!object.bytes.is_empty());
        let object_path = output_directory.join(format!("{}.o", object.object_id));
        assert_eq!(std::fs::read(&object_path).unwrap(), object.bytes);
        std::fs::remove_dir_all(&output_directory).expect("remove temporary native output");
    }

    #[test]
    fn real_typescript_numeric_loop_is_native_eligible_after_runtime_number_guards() {
        let source_text = include_str!("../../backend-codegen/sources/ogm62-independent-loop.ts");
        let document = compile_typescript_function("sumFiveMapped", source_text);

        let NativeFunctionEligibility::Native { work_units } =
            assess_function(&document).expect("candidate admission returns a decision")
        else {
            let core_ir_lowering::LoweringDecision::PortableFallback { reasons } =
                core_ir_lowering::lower_function_with_number_guard(&document)
                    .expect("guarded lowerer returns fallback diagnostics")
            else {
                panic!("candidate and lowerer admission decisions must agree");
            };
            panic!(
                "real OGM-62 TypeScript loop must be native eligible after verified Number guards: {reasons:#?}"
            );
        };
        assert!(work_units > 0 && work_units <= MAX_NATIVE_WORK_UNITS_PER_POLL);

        let core_ir_lowering::LoweringDecision::Native {
            function: native_plan,
        } = core_ir_lowering::lower_function_with_number_guard(&document)
            .expect("lowerer returns its verified native plan")
        else {
            panic!("guarded source-level lowerer and candidate admission must agree");
        };
        assert_eq!(native_plan.parameters.len(), 3);
        assert_eq!(native_plan.stack_bindings.len(), 5);
        assert_eq!(
            native_plan
                .stack_bindings
                .iter()
                .filter(|binding| binding.kind == ogma_core_ir::BindingKind::Parameter)
                .count(),
            3
        );
        assert_eq!(
            native_plan
                .stack_bindings
                .iter()
                .filter(|binding| binding.kind == ogma_core_ir::BindingKind::Let)
                .count(),
            2
        );
        assert!(native_plan.stack_bindings.iter().all(|binding| {
            binding.mutable && binding.value_type == core_ir_lowering::NativeType::F64
        }));
        let native_binding_operations = native_plan
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter(|instruction| {
                matches!(
                    instruction.operation,
                    core_ir_lowering::NativeOperation::BindingLoad { .. }
                        | core_ir_lowering::NativeOperation::BindingStore { .. }
                )
            })
            .count();
        assert!(
            native_binding_operations > 0,
            "the source-level plan must contain explicit stack load/store operations"
        );
        let mut tampered_plan = (*native_plan).clone();
        tampered_plan.stack_bindings.clear();
        assert!(
            core_ir_lowering::verify_native_function(&tampered_plan).is_err(),
            "native verifier must reject binding operations without their lexical slot descriptors"
        );

        let output_directory = std::env::temp_dir().join(format!(
            "ogma-cranelift-ogm62-source-loop-{}",
            std::process::id()
        ));
        if output_directory.exists() {
            std::fs::remove_dir_all(&output_directory)
                .expect("remove stale native source-loop output");
        }
        let NativeCompilationDecision::Native(object) =
            compile_function(&document, &output_directory)
                .expect("real source-level numeric loop compiles to native object")
        else {
            panic!("native eligibility and code generation must share one admission policy");
        };
        assert_eq!(object.work_units, work_units);
        assert!(
            object
                .signature
                .starts_with("ogma.native-f64-debug-poll:args=3:return=f64:")
        );
        assert!(object.safepoint_ids.contains(&object.entry_safepoint_id));
        assert!(object.safepoint_ids.len() >= 3);
        assert!(
            object
                .safepoint_ids
                .windows(2)
                .all(|pair| pair[0] < pair[1])
        );
        assert!(object.signature.contains(&format!(
            "entry_poll={}:safepoints=",
            object.entry_safepoint_id
        )));
        assert!(!object.bytes.is_empty());
        assert!(
            output_directory
                .join(format!("{}.o", object.object_id))
                .is_file()
        );

        let CandidateFunctionPlan::Native {
            function: debug_function,
            polling_safepoints: debug_safepoints,
            ..
        } = candidate_function_plan(&document)
            .expect("the same verified source should produce the debug polling plan")
        else {
            panic!("the source-level loop must remain eligible for debug polling");
        };
        let debug_object_path = output_directory.join("debug-polling.o");
        let (_debug_compile_ns, debug_code_size, debug_code_ranges, debug_safepoint_ranges) =
            core_ir_lowering::compile_cranelift_polling_with_source_locations(
                &debug_function,
                &debug_safepoints,
                &debug_object_path,
            )
            .expect("Cranelift should retain exact machine locations for every poll site");
        assert!(debug_code_size > 0);
        assert!(!debug_code_ranges.is_empty());
        assert_eq!(
            debug_safepoint_ranges
                .iter()
                .map(|range| range.safepoint_id)
                .collect::<Vec<_>>(),
            debug_safepoints.safepoint_ids,
            "every stable OGM-65 poll identity must resolve to exactly one native location"
        );
        assert!(
            debug_safepoint_ranges.iter().all(|range| {
                range.native_offset < range.code_end && range.code_end <= debug_code_size
            }),
            "native poll ranges must be in bounds"
        );
        assert!(
            debug_safepoint_ranges
                .iter()
                .any(|range| matches!(range.source, ogma_core_ir::Source::User { .. })),
            "native poll ranges must retain exact user-source locations"
        );
        let generated_entry_poll = debug_safepoint_ranges
            .iter()
            .find(|range| range.safepoint_id == 29)
            .expect("the generated parameter-environment poll must have native metadata");
        assert!(
            matches!(
                &generated_entry_poll.source,
                ogma_core_ir::Source::Generated { reason, bindings, .. }
                    if reason == "initialize function parameter environment binding"
                        && bindings == &["binding_1"]
            ),
            "generated Runtime work must retain its original generated-code provenance"
        );
        let mut poll_offsets = debug_safepoint_ranges
            .iter()
            .map(|range| range.native_offset)
            .collect::<Vec<_>>();
        poll_offsets.sort_unstable();
        assert!(
            poll_offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "each static poll site must have a distinct emitted machine-code offset"
        );
        assert!(
            debug_object_path.is_file(),
            "the offset map must be produced from the exact object that was emitted"
        );

        std::fs::remove_dir_all(&output_directory)
            .expect("remove temporary native source-loop output");
    }

    #[test]
    fn numeric_stack_slot_policy_fails_closed_for_captures_dynamic_stores_and_tdz_reads() {
        let captured = compile_typescript_function(
            "capturedNumber",
            r#"
function capturedNumber(seed: number): number {
    let value: number = seed;
    function readValue(): number { return value; }
    value = value + 1;
    return readValue();
}
"#,
        );
        let NativeFunctionEligibility::PortableFallback { reasons } =
            assess_function(&captured).expect("captured function receives a decision")
        else {
            panic!("captured lexical cells must not be lowered to native scalar stack slots");
        };
        assert!(reasons.iter().any(|reason| {
            reason == "native.closure_create_fallback"
                || reason == "native.lexical_environment_fallback"
        }));

        let dynamic_store = compile_typescript_function(
            "dynamicStore",
            r#"
function dynamicStore(seed: number): number {
    let value: number = seed;
    value = "not-a-number" as any;
    return value as number;
}
"#,
        );
        let NativeFunctionEligibility::PortableFallback { reasons } =
            assess_function(&dynamic_store).expect("dynamic store receives a decision")
        else {
            panic!("a boxed/non-Number lexical store must not enter an F64 stack slot");
        };
        assert!(reasons.iter().any(|reason| {
            reason == "native.lexical_environment_fallback"
                || reason == "native.dynamic_add_fallback"
        }));

        let tdz_read = compile_typescript_function(
            "tdzRead",
            r#"
function tdzRead(): number {
    let value: number;
    value = value + 1;
    return value;
}
"#,
        );
        let NativeFunctionEligibility::PortableFallback { reasons } =
            assess_function(&tdz_read).expect("read-before-initialization receives a decision")
        else {
            panic!("a read before the first lexical initialization store must remain portable");
        };
        assert!(
            reasons
                .iter()
                .any(|reason| reason == "native.lexical_environment_fallback"),
            "TDZ fallback reason must remain explicit: {reasons:#?}"
        );
    }

    #[test]
    fn canonical_numeric_loop_emits_a_runtime_polled_native_object() {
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
        let NativeFunctionEligibility::Native { work_units } = eligibility else {
            panic!(
                "a scalar CFG with a bounded Runtime poll in every block must be native eligible: {eligibility:?}"
            );
        };
        assert!(work_units > 0 && work_units <= MAX_NATIVE_WORK_UNITS_PER_POLL);

        let decision = compile_function(&document, &output_directory)
            .expect("loop candidate compilation must return a decision");
        let NativeCompilationDecision::Native(object) = decision else {
            panic!("a loop with generated back-edge polls must be emitted natively");
        };
        assert_eq!(object.work_units, work_units);
        assert!(object.signature.contains(&format!("max_poll={work_units}")));
        assert!(
            !object.bytes.is_empty(),
            "Cranelift must emit the polling-aware CFG object"
        );
        let object_path = output_directory.join(format!("{}.o", object.object_id));
        assert!(
            object_path.is_file(),
            "Cranelift must write the loop object"
        );
        assert_eq!(
            std::fs::read(object_path).expect("read emitted loop object"),
            object.bytes
        );
        std::fs::remove_dir_all(&output_directory).expect("remove temporary loop object output");
    }

    #[test]
    fn runtime_backed_object_allocation_remains_portable() {
        let document = parse_and_verify(include_str!(
            "../../../tests/core-ir/fixtures/positive-native-object-create.json"
        ))
        .expect("Runtime-backed object allocation Core IR fixture must verify");
        let function = match core_ir_lowering::lower_function(&document)
            .expect("object allocation must be representable as a verified Runtime-backed plan")
        {
            core_ir_lowering::LoweringDecision::Native { function } => *function,
            core_ir_lowering::LoweringDecision::PortableFallback { reasons } => {
                panic!(
                    "object allocation fixture should reach the application admission policy: {reasons:#?}"
                );
            }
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
        assert!(work_units > 0 && work_units <= MAX_NATIVE_WORK_UNITS_PER_POLL);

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
            "two operations plus the block terminator are charged in the block poll"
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
