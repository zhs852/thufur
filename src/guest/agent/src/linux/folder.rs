use std::{fs, io, os::unix::fs::symlink, path::Path};

pub const MOUNT: &str = "/media/Thufur";

pub fn start() -> bool {
    if !mounted() {
        return false;
    }
    if let Some(home) = std::env::var_os("HOME") {
        let link = Path::new(&home).join("Thufur");
        let place = match fs::symlink_metadata(&link) {
            Ok(metadata) if metadata.is_symlink() => fs::read_link(&link)
                .is_ok_and(|target| target != Path::new(MOUNT))
                .then(|| fs::remove_file(&link)),
            // An empty directory only; removing one with files fails.
            Ok(metadata) if metadata.is_dir() => Some(fs::remove_dir(&link)),
            Ok(_) => None,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Ok(())),
            Err(_) => None,
        };
        if let Some(Ok(())) = place {
            let _ = symlink(MOUNT, &link);
        }
    }
    true
}

fn mounted() -> bool {
    let Ok(mounts) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    mounts.lines().any(|line| {
        let fields: Vec<&str> = line.split(' ').collect();
        let kind = fields.iter().skip_while(|field| **field != "-").nth(1);
        fields.get(4) == Some(&MOUNT) && kind == Some(&"virtiofs")
    })
}
