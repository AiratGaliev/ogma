use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use ogma_embedding::{Context, ExportFunctionDescriptor, ExportModuleDescriptor, ogma_export};
use ogma_host::{ApplicationHostBindings, run_with_initializer};

static CALLS: AtomicUsize = AtomicUsize::new(0);
static LAST_ENTITY_ID: AtomicU64 = AtomicU64::new(0);
static LAST_VELOCITY_X: AtomicU64 = AtomicU64::new(0);
static LAST_VELOCITY_Y: AtomicU64 = AtomicU64::new(0);

#[ogma_export(name = "setLinearVelocity", id = 4_000_201)]
pub fn set_linear_velocity(entity_id: f64, velocity_x: f64, velocity_y: f64) -> f64 {
    LAST_ENTITY_ID.store(entity_id.to_bits(), Ordering::SeqCst);
    LAST_VELOCITY_X.store(velocity_x.to_bits(), Ordering::SeqCst);
    LAST_VELOCITY_Y.store(velocity_y.to_bits(), Ordering::SeqCst);
    CALLS.fetch_add(1, Ordering::SeqCst);
    velocity_x
}

static FUNCTIONS: &[&ExportFunctionDescriptor] = &[&__OGMA_EXPORT_set_linear_velocity];

static MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:brick-breaker-engine",
    version: "1.0.0",
    required_capabilities: 0,
    functions: FUNCTIONS,
    types: &[],
};

fn initialize(context: &mut Context<'_>) -> Result<ApplicationHostBindings, String> {
    context
        .register_export_module(&MODULE, vec![__OGMA_BINDING_set_linear_velocity()])
        .map_err(|error| format!("cannot register Brick Breaker EngineApi module: {error}"))?;
    Ok(ApplicationHostBindings::default())
}

fn main() {
    let metadata_query = matches!(
        std::env::args_os().nth(1).as_deref(),
        Some(flag)
            if flag == std::ffi::OsStr::new("--target-triple")
                || flag == std::ffi::OsStr::new("--runtime-abi-json")
                || flag == std::ffi::OsStr::new("--help")
                || flag == std::ffi::OsStr::new("-h")
    );
    let exit_code = run_with_initializer(initialize);
    if !metadata_query {
        println!(
            "OGMA_BRICK_BREAKER_PHYSICS_CALLS={},ENTITY_ID={},VX={},VY={}",
            CALLS.load(Ordering::SeqCst),
            f64::from_bits(LAST_ENTITY_ID.load(Ordering::SeqCst)),
            f64::from_bits(LAST_VELOCITY_X.load(Ordering::SeqCst)),
            f64::from_bits(LAST_VELOCITY_Y.load(Ordering::SeqCst)),
        );
    }
    std::process::exit(exit_code);
}
