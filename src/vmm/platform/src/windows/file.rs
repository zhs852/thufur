use super::{FileExt, information};
use std::{
    fs::File,
    io,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Foundation::ERROR_MORE_DATA,
    Storage::FileSystem::{FILE_COMPRESSION_INFO, FileCompressionInfo},
    System::{
        IO::DeviceIoControl,
        Ioctl::{
            DUPLICATE_EXTENTS_DATA, FILE_ALLOCATED_RANGE_BUFFER, FILE_SET_SPARSE_BUFFER,
            FILE_ZERO_DATA_INFORMATION, FSCTL_DUPLICATE_EXTENTS_TO_FILE,
            FSCTL_QUERY_ALLOCATED_RANGES, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA,
        },
    },
};

pub fn allocated(file: &File) -> io::Result<u64> {
    // SAFETY: The class fills this structure.
    match unsafe { information::<FILE_COMPRESSION_INFO>(file, FileCompressionInfo) } {
        Ok(info) => Ok(info.CompressedFileSize as u64),
        // exFAT and FAT32 refuse the class.
        Err(_) => Ok(file.metadata()?.len()),
    }
}

fn control<T>(file: &File, code: u32, input: &T) -> io::Result<()> {
    // SAFETY: These synchronous file controls read only the supplied input.
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            ptr::from_ref(input).cast(),
            size_of_val(input) as u32,
            ptr::null_mut(),
            0,
            &mut 0,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn create_sparse(path: &Path) -> io::Result<File> {
    let file = File::create_new(path)?;
    // exFAT and FAT32 have no sparse files.
    let _ = control(
        &file,
        FSCTL_SET_SPARSE,
        &FILE_SET_SPARSE_BUFFER { SetSparse: true },
    );
    Ok(file)
}

pub fn punch(file: &File, offset: u64, len: u64) {
    let range = FILE_ZERO_DATA_INFORMATION {
        FileOffset: offset as i64,
        BeyondFinalZero: (offset + len) as i64,
    };
    let _ = control(file, FSCTL_SET_ZERO_DATA, &range);
}

/// Clones `source` to the new file `to`, sharing its storage. Fails where the
/// volume cannot.
pub fn clone_file(source: &File, to: &Path) -> io::Result<()> {
    let target = create_sparse(to)?;
    let cloned = clone_extents(source, &target, source.metadata()?.len());
    drop(target);
    cloned.inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

fn clone_extents(from: &File, to: &File, size: u64) -> io::Result<()> {
    to.set_len(size)?;
    // ReFS clones whole clusters in ranges smaller than 4 GiB.
    let end = size & !0xffff;
    let mut at = 0;
    while at < end {
        let bytes = (end - at).min(1 << 30);
        let range = DUPLICATE_EXTENTS_DATA {
            FileHandle: from.as_raw_handle(),
            SourceFileOffset: at as i64,
            TargetFileOffset: at as i64,
            ByteCount: bytes as i64,
        };
        control(to, FSCTL_DUPLICATE_EXTENTS_TO_FILE, &range)?;
        at += bytes;
    }
    let mut tail = vec![0; (size - end) as usize];
    from.read_exact_at(&mut tail, end)?;
    to.write_all_at(&tail, end)
}

pub fn data_range(file: &File, at: u64, size: u64) -> (u64, u64) {
    let query = FILE_ALLOCATED_RANGE_BUFFER {
        FileOffset: at as i64,
        Length: (size - at) as i64,
    };
    let mut data = FILE_ALLOCATED_RANGE_BUFFER::default();
    let len = size_of_val(&data) as u32;
    let mut received = 0;
    // SAFETY: Both buffers live through the synchronous request.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_QUERY_ALLOCATED_RANGES,
            (&raw const query).cast(),
            len,
            (&raw mut data).cast(),
            len,
            &mut received,
            ptr::null_mut(),
        )
    };
    if ok == 0 && io::Error::last_os_error().raw_os_error() != Some(ERROR_MORE_DATA as i32) {
        return (at, size);
    }
    if received == 0 && ok != 0 {
        return (size, size);
    }
    let start = data.FileOffset as u64;
    let end = start.saturating_add(data.Length as u64).min(size);
    if received == len && end > at.max(start) {
        (at.max(start), end)
    } else {
        (at, size)
    }
}

/// `path` without the `\\?\` prefix that canonical paths carry, for
/// people and for programs that do not read it, such as Explorer.
pub fn plain_path(path: &Path) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => PathBuf::from(format!(r"\\{share}")),
            None => PathBuf::from(rest),
        },
        None => path.to_owned(),
    }
}
