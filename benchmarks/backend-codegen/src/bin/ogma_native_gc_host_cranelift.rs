// Cargo-managed host linked against the Cranelift OGM-65 object.
include!("../ogma_native_gc_host.rs");

fn main() -> anyhow::Result<()> {
    let manifest = std::env::args_os()
        .nth(2)
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("linked OGM-68 host requires a hybrid manifest path"))?;
    run("cranelift", &manifest)
}
