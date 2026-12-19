//! Embed the exact Cargo target used to build the standalone Runtime host.

fn main() {
    let target = std::env::var("TARGET").expect("Cargo must provide TARGET to build scripts");
    println!("cargo:rustc-env=OGMA_HOST_TARGET_TRIPLE={target}");
}
