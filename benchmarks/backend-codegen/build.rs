use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn llvm_config_system_libs(prefix: &Path) -> String {
    let executable = prefix.join("bin").join("llvm-config.exe");
    let output = Command::new(&executable)
        .arg("--system-libs")
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "failed to query LLVM system libraries using {}: {error}",
                executable.display()
            )
        });
    assert!(
        output.status.success(),
        "llvm-config --system-libs failed for {}",
        executable.display()
    );
    String::from_utf8(output.stdout).expect("llvm-config output must be UTF-8")
}

fn main() {
    println!("cargo:rerun-if-env-changed=LLVM_SYS_181_PREFIX");
    println!("cargo:rerun-if-env-changed=OGMA_LLVM_SYSTEM_LIB_DIR");

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }

    let prefix = env::var_os("LLVM_SYS_181_PREFIX")
        .map(PathBuf::from)
        .expect("set LLVM_SYS_181_PREFIX to the LLVM 18.1.x MSVC development package");

    // LLVM 18.1.8's Windows archive lists libxml2s.lib in
    // llvm-config --system-libs but does not ship that archive. Keep
    // llvm-sys' normal static LLVM component linkage and only add the missing
    // third-party system-library directory. Do not substitute LLVM-C.dll:
    // Inkwell/llvm-sys use the full C API and target initialization symbols.
    let system_libs = llvm_config_system_libs(&prefix);
    if !system_libs
        .split_whitespace()
        .any(|library| library.eq_ignore_ascii_case("libxml2s.lib"))
    {
        return;
    }

    let library_dir = env::var_os("OGMA_LLVM_SYSTEM_LIB_DIR")
        .map(PathBuf::from)
        .expect(
            "LLVM requires a static libxml2 archive on MSVC; set OGMA_LLVM_SYSTEM_LIB_DIR \
             to the directory containing libxml2s.lib or libxml2.lib from an x64 MSVC static build",
        );

    // LLVM expects the archive as libxml2s.lib, whereas vcpkg publishes the
    // same static MSVC archive as libxml2.lib. Copy the real archive to
    // Cargo OUT_DIR under LLVM's expected name; never create a stub library.
    let llvm_library = library_dir.join("libxml2s.lib");
    let vcpkg_library = library_dir.join("libxml2.lib");
    let out_dir = PathBuf::from(
        env::var_os("OUT_DIR").expect("Cargo must provide OUT_DIR to the build script"),
    );
    let link_dir = if llvm_library.is_file() {
        library_dir
    } else if vcpkg_library.is_file() {
        let destination = out_dir.join("libxml2s.lib");
        fs::copy(&vcpkg_library, &destination).unwrap_or_else(|error| {
            panic!(
                "failed to alias static vcpkg libxml2 archive {} to {}: {error}",
                vcpkg_library.display(),
                destination.display()
            )
        });
        println!("cargo:rerun-if-changed={}", vcpkg_library.display());
        out_dir
    } else {
        panic!(
            "LLVM system library is missing; expected {} or {}",
            llvm_library.display(),
            vcpkg_library.display()
        );
    };

    println!("cargo:rustc-link-search=native={}", link_dir.display());
}
