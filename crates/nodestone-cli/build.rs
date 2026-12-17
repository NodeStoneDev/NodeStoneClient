//! Give the `nodestone` executable an `$ORIGIN` rpath on Linux so the bundled
//! `libnodestone.so` + its full `.so` closure (shipped next to the binary in the
//! release tarball) are found without LD_LIBRARY_PATH.
//!
//! `--disable-new-dtags` forces the classic `DT_RPATH` (instead of the modern
//! `DT_RUNPATH`). `DT_RUNPATH` applies only to an object's *direct* dependencies,
//! which would break transitive lookups such as `libcurl.so.4 -> libnghttp2.so.14`
//! (those libraries carry no rpath of their own). `DT_RPATH` is inherited for the
//! whole dependency search, so a single `$ORIGIN` entry resolves the closure.
//!
//! On Windows this is a no-op: the DLL search path picks up siblings of the exe
//! automatically, and there is no rpath concept.
//!
//! On macOS the SDK's install name is `@rpath/libnodestone.0.dylib`; the release
//! tarball places the dylib closure beside the binary, so the executable needs
//! an `@executable_path` rpath entry to resolve it without DYLD_LIBRARY_PATH.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" {
        // `-C link-arg` values are appended after the args rustc already emits, so
        // placing `--disable-new-dtags` here wins over any earlier `--enable-...`.
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
        println!("cargo:rustc-link-arg=-Wl,--disable-new-dtags");
    } else if target_os == "macos" {
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path");
    }
}
