//! Binary entrypoint for the self-contained Ogma application Runtime host.

fn main() {
    std::process::exit(ogma_host::run());
}
