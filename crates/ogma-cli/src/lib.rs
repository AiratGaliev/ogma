//! Command-line orchestration for the production Ogma compiler and Runtime.

mod artifact;
mod cli;
mod compiler;
#[cfg(feature = "dap-transport")]
mod dap;
mod module_source;
mod packaging;
mod runner;
mod rust_codegen;

/// Runs the `ogma` command and returns its stable process exit code.
pub fn run_cli(args: Vec<String>) -> u8 {
    cli::run(args)
}
