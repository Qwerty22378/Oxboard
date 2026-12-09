//! Build script for soundboard-vad.
//!
//! 1. The usual KMDF binary configuration from wdk-build.
//! 2. A bindgen pass over the ACX 1.1 headers. Only items declared in the ACX
//!    headers are emitted; everything they refer to (WDFDEVICE, NTSTATUS, ...)
//!    resolves to wdk-sys through the `use wdk_sys::*;` line at the top.
//! 3. Linking against the ACX stub libraryonfi.

use std::{env, path::{Path, PathBuf}, println};

use wdk_build::{BuilderExt, Config};



// ACX version the driver targets. MAtches KMDF 1.32 and the AudioCodec sample.
const ACX_MAJOR: u32 = 1;
const ACX_MINOR: u32 = 1;

fn main() -> Result<(), wdk_build::ConfigError> {
    wdk_build::configure_wdk_binary_build()?;

    let config = Config::from_env_auto()?;
    let acx_ver = format!("{ACX_MAJOR}.{ACX_MINOR}");

    let km_include = config
        .include_paths()?
        .find(|p| ends_with(p, &["km"]))
        .expect("wdk-build returned no ...\\Include\\<ver>\\km path");
    let acx_include = km_include.join("acx").join("km").join(&acx_ver);

    let km_lib = config
        .library_paths()?
        .find(|p| ends_with(p, &["km", "x64"]))
        .expect("wdk-build returned no ...\\Include\\<ver>\\km\\x64 path");
    let acx_lib = km_lib.join("acx").join("km").join(&acx_ver);

    assert!(
        acx_include.join("acx.h").is_file(),
        "acx.h not found in {}",
        acx_include.display()
    );
    assert!(
        acx_lib.join("acxstub.lib").is_file(),
        "acxstub.lib not found in {}",
        acx_lib.display()
    );

    
    // ---- bindgen over acx.h ----------------------------------------------
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let wrapper = out_dir.join("acx_wrapper.h");
    std::fs::write(
        &wrapper,
        "#include <ntddk.h>\n#include <wdf.h>\n#include <acx.h>\n",
    )
    .expect("failed to write acx_wrapper.h");

    // Matches any header under ...\acx\km\1.1\, with either path separator.
    let acx_headers = format!(r".*[\\/]acx[\\/]km[\\/]{ACX_MAJOR}\.{ACX_MINOR}[\\/].*");

    bindgen::Builder::wdk_default(&config)?
        .header(wrapper.to_string_lossy())
        .clang_arg(format!("-I{}", acx_include.display()))
        .clang_arg(format!("-DACX_VERSION_MAJOR={ACX_MAJOR}"))
        .clang_arg(format!("-DACX_VERSION_MINOR={ACX_MINOR}"))
        .allowlist_file(&acx_headers)
        .allowlist_recursively(false)
        .raw_line("use wdk_sys::*;")
        // Keeps the generated code compatible with unsafe_op_in_unsafe_fn.
        .wrap_unsafe_ops(true)
        .layout_tests(false)
        .generate()
        .expect("bindgen failed on acx.h")
        .write_to_file(out_dir.join("acx.rs"))
        .expect("failed to write acx.rs");

    for header in ["acx.h"] {
        println!("cargo::rerun-if-changed={}", acx_include.join(header).display());
    }

    // ---- link the ACX stub -----------------------------------------------
    println!("cargo::rustc-link-search={}", acx_lib.display());
    println!("cargo::rustc-link-lib=static=acxstub");

    Ok(())

}


/// True if the last components of `path` equal `tail` (case-insensitive,
/// since Windows Kits paths are not consistently cased).
fn ends_with(path: &Path, tail: &[&str]) -> bool {
    let comps: Vec<_> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    comps.len() >= tail.len()
        && comps[comps.len() - tail.len()..]
            .iter()
            .zip(tail)
            .all(|(c, t)| c == &t.to_ascii_lowercase())
}

