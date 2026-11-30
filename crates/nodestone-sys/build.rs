//! Links the Nodestone SDK C ABI and stages its runtime libraries next to the
//! binary.
//!
//! * Windows: stages the `nodestone.dll` + dependency DLL closure into the target
//!   `deps` dir so `cargo run`/`cargo test` work without a manual PATH edit.
//! * Linux: links `libnodestone.so` from the bundle's `lib/` dir and expects the
//!   runtime `.so` closure to sit beside the executable (rpath `$ORIGIN`, set on
//!   the CLI binary) or to be reachable via `LD_LIBRARY_PATH=<bundle>/lib`. No
//!   Windows DLLs are touched.
//!
//! Resolution order for the SDK directory (`NODESTONE_SDK_DIR` wins):
//!   1. `$NODESTONE_SDK_DIR`            — explicit override
//!   2. `<repo>/sdk`                    — vendored/prebuilt SDK dropped into the repo
//!   3. `<repo>/../NodeStoneSDK`        — sibling checkout next to this repo
//!   4. `<repo>/../NodeStoneSDK/build`  — sibling checkout's build tree
//!
//! From the SDK dir we look for the import library under `build/`, `lib/`, or the
//! dir itself. On Windows the runtime is `nodestone.dll` plus its dependency DLL
//! closure (libtorrent, libstdc++, openssl, ...). Those are copied beside the
//! test/example executables by writing `cargo:rustc-link-search` for the SDK and
//! its dependency directories, and by staging DLLs into `OUT_DIR/../deps` so
//! `cargo run`/`cargo test` can load them without a manual PATH edit.
//!
//! Nothing here panics on a missing optional piece: a clear `cargo:warning` tells
//! the user what to set, and the link ultimately fails with the SDK recipe.

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=NODESTONE_SDK_DIR");
    println!("cargo:rerun-if-changed=build.rs");

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest_dir.clone());

    let sdk_dir = locate_sdk(&repo_root);

    let Some(sdk_dir) = sdk_dir else {
        println!(
            "cargo:warning=Nodestone SDK not found. Set NODESTONE_SDK_DIR to a NodeStoneSDK \
             checkout (with a built nodestone.dll/libnodestone), or drop a prebuilt SDK into \
             <repo>/sdk. See crates/nodestone-sys/README.md."
        );
        // Still allow `cargo metadata`/`cargo check` of downstream crates that do
        // not touch the FFI by pointing at a nonexistent dir; the link step will
        // produce the actionable error.
        return;
    };
    println!("cargo:warning=Using Nodestone SDK at {}", sdk_dir.display());

    // Where the import library lives.
    let import_dirs = candidate_import_dirs(&sdk_dir);
    for dir in &import_dirs {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    if target_os == "windows" {
        // Windows: stage runtime DLLs so tests/examples can load them.
        let dll_dirs = candidate_runtime_dirs(&sdk_dir, &repo_root);
        for dir in &dll_dirs {
            println!("cargo:rustc-link-search=native={}", dir.display());
        }
        stage_windows_runtime(&dll_dirs, &sdk_dir);

        // The gnu toolchain supplies the C runtime; these are the Win32 system
        // libs the C ABI actually references.
        println!("cargo:rustc-link-lib=dylib=ws2_32");
        println!("cargo:rustc-link-lib=dylib=wsock32");
        println!("cargo:rustc-link-lib=dylib=crypt32");
    } else {
        // Linux / other Unix: link `libnodestone.so` from the bundle's `lib/` dir.
        // `candidate_import_dirs` above already adds `lib/`, but make the intent
        // explicit and warn early if the shared library is missing.
        let lib_dir = sdk_dir.join("lib");
        if lib_dir.is_dir() {
            println!("cargo:rustc-link-search=native={}", lib_dir.display());
        }
        let has_so = lib_dir.join("libnodestone.so").is_file()
            || lib_dir.join("libnodestone.so.0").is_file()
            || sdk_dir.join("libnodestone.so").is_file();
        if !has_so {
            println!(
                "cargo:warning=libnodestone.so not found under {} — set NODESTONE_SDK_DIR to a \
                 Linux native bundle (with include/ and lib/libnodestone.so).",
                sdk_dir.display()
            );
        }
        // The runtime `.so` closure is resolved next to the executable at runtime
        // (rpath `$ORIGIN` on the CLI binary) or via LD_LIBRARY_PATH=<bundle>/lib.
        // Nothing is copied here: a staged copy would go stale after an SDK bump.
        println!("cargo:rerun-if-env-changed=LD_LIBRARY_PATH");
    }
}

fn locate_sdk(repo_root: &Path) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("NODESTONE_SDK_DIR") {
        let p = PathBuf::from(explicit);
        if p.is_dir() {
            return Some(p);
        }
        println!(
            "cargo:warning=NODESTONE_SDK_DIR={} is not a directory; ignoring it.",
            p.display()
        );
    }
    let candidates = [
        repo_root.join("sdk"),
        repo_root
            .parent()
            .map(|p| p.join("NodeStoneSDK"))
            .unwrap_or_default(),
        repo_root
            .parent()
            .map(|p| p.join("NodeStoneSDK").join("build"))
            .unwrap_or_default(),
    ];
    for c in candidates {
        if !c.as_os_str().is_empty() && c.is_dir() {
            // A usable SDK dir must contain the public header and *some* nodestone
            // artifact (import lib / dll).
            if c.join("include")
                .join("nodestone")
                .join("c_api.h")
                .is_file()
                || has_nodestone_artifact(&c)
            {
                return Some(c);
            }
        }
    }
    None
}

fn has_nodestone_artifact(dir: &Path) -> bool {
    [
        "nodestone.dll",
        "libnodestone.dll.a",
        "libnodestone.so",
        "libnodestone.dylib",
    ]
    .iter()
    .any(|name| dir.join(name).is_file() || dir.join("build").join(name).is_file())
}

fn candidate_import_dirs(sdk_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for rel in ["", "build", "lib", "lib64", "bin"] {
        let d = if rel.is_empty() {
            sdk_dir.to_path_buf()
        } else {
            sdk_dir.join(rel)
        };
        if d.is_dir() {
            out.push(d);
        }
    }
    out
}

/// Directories that carry `nodestone.dll` and its dependency DLL closure.
fn candidate_runtime_dirs(sdk_dir: &Path, repo_root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if p.is_dir() && !out.contains(&p) {
            out.push(p);
        }
    };
    push(sdk_dir.to_path_buf());
    push(sdk_dir.join("build"));
    push(sdk_dir.join("bin"));
    // Optional user-provided dependency bundle.
    push(repo_root.join("runtime-deps"));
    push(repo_root.join("sdk").join("runtime-deps"));
    // Well-known developer locations for the patched libtorrent + msys2 ucrt DLLs.
    if let Ok(lt) = std::env::var("NODESTONE_LIBTORRENT_DIR") {
        push(PathBuf::from(lt));
    }
    push(PathBuf::from("C:/build/lt-ucrt"));
    push(PathBuf::from("C:/msys64/ucrt64/bin"));
    out
}

/// Copy the runtime DLLs into `OUT_DIR/../deps` (next to built exes) and every
/// missing dependency directory's DLLs there too, so `cargo run` works.
fn stage_windows_runtime(dll_dirs: &[PathBuf], sdk_dir: &Path) {
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let out_dir = PathBuf::from(out_dir);
    // OUT_DIR = target/<profile>/build/<pkg>-<hash>/out. The binaries that load
    // these DLLs live in target/<profile>/deps, a sibling of `build`, so walk up
    // to `build` and take its parent rather than counting ancestors: counting is
    // what put them in build/deps, where only PATH could have saved us.
    let Some(profile_dir) = out_dir
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|build| build.parent())
    else {
        return;
    };
    let target_deps = profile_dir.join("deps");
    let _ = std::fs::create_dir_all(&target_deps);

    // Preferred: a prebuilt native bundle under <sdk>/bin carries the complete,
    // verified DLL closure (the fixed list below is only a dev-time fallback and
    // can miss transitive deps such as curl's libngtcp2/libnghttp3/libiconv).
    let bundle_bin = sdk_dir.join("bin");
    let mut bundle_staged = false;
    if bundle_bin.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&bundle_bin) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let is_dll = name.to_ascii_lowercase().ends_with(".dll");
                if !is_dll && name != "ca-bundle.crt" {
                    continue;
                }
                let dest = target_deps.join(name);
                if dest.is_file() {
                    bundle_staged = true;
                    continue;
                }
                if std::fs::copy(&path, &dest).is_ok() {
                    bundle_staged = true;
                }
            }
        }
    }
    if bundle_staged {
        println!(
            "cargo:warning=staged full DLL closure from bundle {}",
            bundle_bin.display()
        );
        return;
    }

    let wanted = [
        "nodestone.dll",
        "libtorrent-rasterbar.dll",
        "libgcc_s_seh-1.dll",
        "libstdc++-6.dll",
        "libwinpthread-1.dll",
        "libcrypto-3-x64.dll",
        "libssl-3-x64.dll",
        "libcurl-4.dll",
        "libsqlite3-0.dll",
        "libzstd.dll",
        "zlib1.dll",
        "libbrotlidec.dll",
        "libbrotlicommon.dll",
        "libidn2-0.dll",
        "libnghttp2-14.dll",
        "libnghttp3-9.dll",
        "libngtcp2-16.dll",
        "libngtcp2_crypto_ossl-0.dll",
        "libiconv-2.dll",
        "libintl-8.dll",
        "libunistring-5.dll",
        "libssh2-1.dll",
        "libpsl-5.dll",
        "ca-bundle.crt",
    ];

    for name in wanted {
        // Skip if already staged.
        let dest = target_deps.join(name);
        if dest.is_file() {
            continue;
        }
        for dir in dll_dirs {
            let src = dir.join(name);
            if src.is_file() {
                if std::fs::copy(&src, &dest).is_ok() {
                    println!("cargo:warning=staged {} from {}", name, dir.display());
                }
                break;
            }
        }
    }

    // Also stage whatever ca bundle the SDK ships (best effort).
    let sdk_ca = sdk_dir.join("ca-bundle.crt");
    if sdk_ca.is_file() {
        let _ = std::fs::copy(&sdk_ca, target_deps.join("ca-bundle.crt"));
    }
}
