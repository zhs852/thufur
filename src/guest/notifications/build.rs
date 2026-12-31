use std::{env, fs, path::Path};

#[path = "../agent/resource.rs"]
#[allow(dead_code)]
mod resource;

fn main() {
    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    println!("cargo:rerun-if-changed=listener.manifest");
    let mut resources = resource::Resources::default();
    resources.add(24, 1, 0x1030, include_bytes!("listener.manifest"));
    let file = Path::new(&env::var_os("OUT_DIR").unwrap()).join("listener.res");
    fs::write(&file, resources.into_bytes()).unwrap();
    println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
    println!("cargo:rustc-link-arg-bins={}", file.display());
}
