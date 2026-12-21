//! Build-time target identity for the CLI and bundled application host.

fn main() {
    let target = std::env::var("TARGET").expect("Cargo must provide TARGET to build scripts");
    println!("cargo:rustc-env=OGMA_CLI_TARGET_TRIPLE={target}");
}
