//! Links libtpms.
use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=DEPS_ROOT");
    let root = env::var_os("DEPS_ROOT").map(PathBuf::from);
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    if os == "windows" {
        if let Some(root) = root {
            let lib = root.join("lib");
            println!("cargo:rustc-link-search=native={}", lib.display());
            for file in ["tpms.lib", "libcrypto.lib"] {
                println!("cargo:rerun-if-changed={}", lib.join(file).display());
            }
        }
        println!("cargo:rustc-link-lib=static=tpms");
        println!("cargo:rustc-link-lib=static=libcrypto");
        for lib in ["advapi32", "crypt32", "user32"] {
            println!("cargo:rustc-link-lib={lib}");
        }
        return;
    }
    if os != "macos" {
        // Other hosts link the distribution's shared libtpms, which brings
        // its own libcrypto; DEPS_ROOT names a prefix holding it elsewhere.
        if let Some(root) = root {
            for lib in ["lib64", "lib"] {
                println!(
                    "cargo:rustc-link-search=native={}",
                    root.join(lib).display()
                );
            }
        }
        println!("cargo:rustc-link-lib=dylib=tpms");
        return;
    }
    // libtpms and the OpenSSL libcrypto it needs come from `make deps`.
    let root = root.unwrap_or_else(|| {
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../.build/macos-native")
    });
    let lib = root.join("prefix/lib");
    assert!(
        lib.join("libtpms.a").exists(),
        "libtpms is missing from {}; run `make deps`.",
        lib.display()
    );
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=static=tpms");
    println!("cargo:rustc-link-lib=static=crypto");
    println!("cargo:rerun-if-changed={}", lib.join("libtpms.a").display());
}
