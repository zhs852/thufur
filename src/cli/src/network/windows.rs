use std::{io, os::windows::process::CommandExt, path::PathBuf, process::Command};

pub(super) fn socket() -> io::Result<PathBuf> {
    thufur_platform::socket_path("thufur-lan.sock")
}

pub(super) fn detach(command: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
}
