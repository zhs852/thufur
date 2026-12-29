//! Index packages by ID so disconnected volumes keep their library entries.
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

    pub(crate) fn track(&mut self, id: Uuid, path: &Path) -> Result<bool, String> {
        let linked = path.parent() != self.file.parent();
        self.set(id, linked.then_some(path)).map_err(|error| format!(
            "The virtual machine was saved at {}. Open the package to add it to the library. {error}",
            thufur_platform::plain_path(path).display()
        ))?;
        Ok(linked)
    }

    pub(crate) fn set(&mut self, id: Uuid, path: Option<&Path>) -> Result<(), String> {
        if self.get(id) == path {
            return Ok(());
        }
        let mut paths = self.paths.clone();
        if let Some(path) = path {
            paths.insert(id, path.to_owned());
        } else {
            paths.remove(&id);
        }
        let bytes = serde_json::to_vec_pretty(&paths).map_err(|e| e.to_string())?;
        thufur_platform::replace_file(&self.file, &bytes).map_err(|e| e.to_string())?;
        self.paths = paths;
        Ok(())
    }
}
