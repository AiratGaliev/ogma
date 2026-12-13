//! Shared native-object integration host for the isolated OGM-64 proof.
//!
//! Cargo compiles this source as two separate binaries so its normal target
//! dependency metadata and configured linker are used for each native object.

use ogma_embedding::{Engine, EngineConfig};

unsafe extern "C" {
    #[link_name = "ogma_ogm63_fn0"]
    fn ogma_native_entry(left: f64, right: f64) -> f64;
}

fn main() {
    let backend = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "unknown".to_owned());
    let abi = ogma_embedding::ogma_abi_version();
    if abi.major != ogma_embedding::ABI_VERSION
        || abi.minor != ogma_embedding::ABI_MINOR
        || abi.patch != ogma_embedding::ABI_PATCH
    {
        eprintln!("Ogma Runtime ABI descriptor disagrees with the compiled embedding API");
        std::process::exit(10);
    }

    let engine = Engine::new(EngineConfig::default())
        .unwrap_or_else(|error| panic!("create Ogma Engine: {error:?}"));
    let mut runtime = engine
        .create_runtime()
        .unwrap_or_else(|error| panic!("create Ogma Runtime: {error:?}"));
    let _context = runtime
        .create_context()
        .unwrap_or_else(|error| panic!("create Ogma Context: {error:?}"));

    let equal = unsafe { ogma_native_entry(7.0, 7.0) };
    let different = unsafe { ogma_native_entry(3.0, 5.0) };
    if equal.to_bits() != 7.0_f64.to_bits() {
        eprintln!("native equality branch returned {equal:?}, expected 7.0");
        std::process::exit(11);
    }
    if different.to_bits() != 5.0_f64.to_bits() {
        eprintln!("native inequality branch returned {different:?}, expected 5.0");
        std::process::exit(12);
    }
    println!(
        "OGM64_RUST_HOST_OK backend={backend} runtime_abi={}.{}.{} results={equal},{different}",
        abi.major,
        abi.minor,
        abi.patch
    );
}
