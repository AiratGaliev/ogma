// Cargo-managed host linked against the LLVM OGM-65 object.
include!("../ogma_native_gc_host.rs");

fn main() -> anyhow::Result<()> {
    run("llvm")
}
