#[path = "../../../../tests/paths.rs"]
mod paths;
use std::path::PathBuf;
use thufur_manager::Resources;
use uuid::Uuid;

pub fn resources() -> Resources {
    let root = paths::root();
    Resources {
        vmm: root.join(if cfg!(windows) {
            "bin/thufur.exe"
        } else {
            "target/release/thufur"
        }),
        firmware: paths::firmware(),
        backend: if cfg!(target_os = "macos") {
            root.join(".build/metal/libthufur_render_metal.dylib")
        } else {
            PathBuf::new()
        },
        tools: None,
        trash: false,
        logs: None,
    }
}

pub fn test_directory() -> PathBuf {
    #[cfg(unix)]
    let root = paths::root().join(".build/manager-tests");
    #[cfg(windows)]
    let root = std::env::temp_dir();
    root.join(Uuid::new_v4().to_string())
}
