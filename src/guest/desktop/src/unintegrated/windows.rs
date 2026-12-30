use std::{
    fs::{self, File},
    io,
    os::windows::fs::OpenOptionsExt,
    path::Path,
};

const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
/// Without it Windows opens no folder.
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

/// Writes a Mark-of-the-Web stream; errors are ignored for volumes without alternate data streams.
pub(crate) fn received(path: &Path) -> io::Result<()> {
    if path.is_file() {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
    Ok(())
}

pub(crate) fn attributes(path: &Path) -> io::Result<File> {
    File::options()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}
