use std::{env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-env-changed=THUFUR_DRIVER_BINDINGS");
    println!("cargo:rerun-if-env-changed=THUFUR_DRIVER_LIBS");
    let target = env::var("TARGET").unwrap();
    let name = env::var("CARGO_PKG_NAME").unwrap();
    if !target.ends_with("-pc-windows-msvc") {
        return;
    }
    let kind = name.strip_prefix("thufur-").unwrap();
    if kind == "net" && env::var_os("CARGO_FEATURE_NDIS").is_none() {
        return;
    }
    assert!(
        kind == "umd"
            || target == "aarch64-pc-windows-msvc"
            || kind == "kmd" && target == "x86_64-pc-windows-msvc"
    );
    let source =
        PathBuf::from(env::var_os("THUFUR_DRIVER_BINDINGS").expect("Use script/build-driver"))
            .join(format!("{kind}.rs"));
    println!("cargo:rerun-if-changed={}", source.display());
    fs::copy(
        source,
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("bindings.rs"),
    )
    .unwrap();
    if kind == "net" {
        let inf = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("thufur-net.inf");
        println!("cargo:rerun-if-changed={}", inf.display());
        let text = fs::read_to_string(&inf).unwrap();
        let version = text
            .lines()
            .find_map(|line| line.strip_prefix("DriverVer="))
            .and_then(|value| value.split(',').nth(1))
            .expect("the INF names a DriverVer");
        let mut parts = version
            .trim()
            .split('.')
            .map(|part| part.parse::<u8>().unwrap());
        let (major, minor) = (parts.next().unwrap(), parts.next().unwrap());
        fs::write(
            PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("version.rs"),
            format!("const DRIVER_MAJOR: u8 = {major};\nconst DRIVER_MINOR: u8 = {minor};\n"),
        )
        .unwrap();
    }
    if kind == "umd" {
        println!("cargo:rustc-link-arg=/DEBUG:NONE");
        // The version information `script/windows/builder.rs` writes for a
        // UMD that Cargo links.
        println!("cargo:rerun-if-env-changed=THUFUR_DRIVER_RESOURCES");
        if let Some(resources) = env::var_os("THUFUR_DRIVER_RESOURCES") {
            let resources = PathBuf::from(resources);
            println!("cargo:rerun-if-changed={}", resources.display());
            println!("cargo:rustc-cdylib-link-arg={}", resources.display());
        }
        let libraries =
            PathBuf::from(env::var_os("THUFUR_DRIVER_LIBS").expect("Missing EWDK libraries"));
        for dir in ["crt", "um"] {
            println!(
                "cargo:rustc-link-search=native={}",
                libraries.join(dir).display()
            );
        }
    }
}
