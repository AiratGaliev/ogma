// Cargo-managed host linked against the Cranelift OGM-65 object.
include!("../ogma_native_gc_host.rs");

fn main() -> anyhow::Result<()> {
    run("cranelift")
}
