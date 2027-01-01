use std::{
    env, fs, io,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        process::CommandExt,
    },
    path::PathBuf,
    process::Command,
};

pub(super) fn socket() -> io::Result<PathBuf> {
    let uid = rustix::process::geteuid().as_raw();
    let base = env::var_os("THUFUR_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(env::temp_dir, PathBuf::from);
    let directory = base.join(format!("thufur-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    let info = directory.symlink_metadata()?;
    if !info.is_dir() || info.uid() != uid || info.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(directory.join("lan.sock"))
}

pub(super) fn detach(command: &mut Command) {
    command.process_group(0);
}
