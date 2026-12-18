//! The packages the library opened where they are, outside its folder, by
//! identity. The app keeps this host's access to each; this keeps the index,
//! so that a package on a disk that is not connected still has its place.
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const FILE: &str = "links.json";

pub(crate) struct Links {
    file: PathBuf,
    paths: BTreeMap<Uuid, PathBuf>,
}

impl Links {
    pub(crate) fn open(root: &Path) -> Result<Self, String> {
        let file = root.join(FILE);
        let paths = match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.to_string()),
        };
        Ok(Self { file, paths })
    }

    pub(crate) fn get(&self, id: Uuid) -> Option<&Path> {
        self.paths.get(&id).map(PathBuf::as_path)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (Uuid, &Path)> {
        self.paths.iter().map(|(id, path)| (*id, path.as_path()))
    }

    pub(crate) fn set(&mut self, id: Uuid, path: &Path) -> Result<(), String> {
        if self.get(id) == Some(path) {
            return Ok(());
        }
        self.paths.insert(id, path.into());
        self.save()
    }

    pub(crate) fn remove(&mut self, id: Uuid) -> Result<(), String> {
        if self.paths.remove(&id).is_none() {
            return Ok(());
        }
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(&self.paths).map_err(|e| e.to_string())?;
        thufur_platform::replace_file(&self.file, &bytes).map_err(|e| e.to_string())
    }
}
