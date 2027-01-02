//! Native evidence modules for the isolated Ogma M0 benchmark harness.
pub mod aot_host_abi;
pub mod native_gc_liveness;
pub mod ogm64_native_object;
pub mod value_ssa_allocator;
pub mod value_ssa_native;

// These focused lowering/codegen tests run as library unit tests so Cargo does
// not link the native host executables before the linker proof has emitted
// their generated object files.
#[cfg(test)]
#[allow(clippy::duplicate_mod)]
#[path = "core_ir_lowering.rs"]
mod core_ir_lowering;

#[cfg(test)]
#[allow(dead_code, clippy::duplicate_mod)]
#[path = "native_execution_codegen.rs"]
mod native_execution_codegen;

#[cfg(test)]
#[allow(dead_code, clippy::duplicate_mod)]
#[path = "native_gc_codegen.rs"]
mod native_gc_codegen;
