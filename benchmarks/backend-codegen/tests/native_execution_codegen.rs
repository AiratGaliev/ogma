#![allow(dead_code)]

#[path = "../src/core_ir_lowering.rs"]
mod core_ir_lowering;
#[path = "../src/native_execution_codegen.rs"]
mod native_execution_codegen;

use anyhow::Result;
use core_ir_lowering::{LoweringDecision, NativeFunction, lower_function};
use native_execution_codegen::{build_codegen_plan, metadata_bytes};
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

    assert_eq!(&bytes[0..8], b"OGM67EX1");
    assert_eq!(u32::from_le_bytes(bytes[8..12].try_into()?), 76);
    assert_eq!(u32::from_le_bytes(bytes[12..16].try_into()?), 1);
    assert_eq!(
        u64::from_le_bytes(bytes[16..24].try_into()?),
        plan.function_id
    );
    assert_eq!(u32::from_le_bytes(bytes[24..28].try_into()?), 0);
    assert_eq!(u32::from_le_bytes(bytes[28..32].try_into()?), 1);
    assert_eq!(
        u32::from_le_bytes(bytes[32..36].try_into()?),
        native_execution_codegen::MAX_WORK_UNITS_PER_POLL
    );
    assert_eq!(
        native_execution_codegen::MAX_WORK_UNITS_PER_POLL,
        1,
        "each generated Core IR operation and CFG edge is polled separately"
    );

    let (encoded_id_chunks, remainder) = bytes[36..].as_chunks::<4>();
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
