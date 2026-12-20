use ogma_embedding::{
    Context, ExportFunctionDescriptor, ExportModuleDescriptor, ogma_export,
};
use ogma_host::{ApplicationHostBindings, run_with_initializer};

#[ogma_export(name = "add", id = 4_000_101)]
pub fn add(left: f64, right: f64) -> f64 {
    left + right
}

static FUNCTIONS: &[&ExportFunctionDescriptor] = &[&__OGMA_EXPORT_add];

static MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:test-host",
    version: "1.0.0",
    required_capabilities: 0,
    functions: FUNCTIONS,
    types: &[],
};

fn initialize(context: &mut Context<'_>) -> Result<ApplicationHostBindings, String> {
    context
        .register_export_module(&MODULE, vec![__OGMA_BINDING_add()])
        .map_err(|error| format!("cannot register test Host Module: {error}"))?;
    Ok(ApplicationHostBindings::default())
}

fn main() {
    std::process::exit(run_with_initializer(initialize));
}
