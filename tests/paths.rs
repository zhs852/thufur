// SPDX-License-Identifier: Apache-2.0
use std::path::PathBuf;

/// Cross-built tests travel with the CLI and the format fixtures.
pub fn root() -> PathBuf {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().unwrap();
        exe.ancestors().nth(2).unwrap().to_owned()
    }
    #[cfg(unix)]
    {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }
}

pub fn firmware() -> PathBuf {
    root().join(if cfg!(windows) {
        "share/thufur"
    } else {
        ".build/firmware"
    })
}
