//! Reading and writing the app's JSON files without losing a damaged one.

use serde::{de::DeserializeOwned, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The file's contents, or `None` if there is none yet. A damaged file is kept beside it
/// as `.bad`, so saving can't erase it.
pub fn load<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match serde_json::from_slice(&data) {
        Ok(value) => Ok(Some(value)),
        Err(e) => {
            let bad = free_name(path);
            fs::rename(path, &bad)?;
            eprintln!("{} is damaged ({}); kept as {}", path.display(), e, bad.display());
            Ok(None)
        }
    }
}

pub fn save<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(value)?)?;
    fs::rename(&tmp, path)
}

fn free_name(path: &Path) -> PathBuf {
    let mut bad = path.with_extension("json.bad");
    let mut n = 2;
    while bad.exists() {
        bad = path.with_extension(format!("json.bad{n}"));
        n += 1;
    }
    bad
}
