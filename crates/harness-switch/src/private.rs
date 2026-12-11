//! Files only the user can read, written for the CLI this process starts and removed once the launch is over.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::paths::Paths;

static WRITTEN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Writes `contents` to a new private file in the state folder and returns its path.
pub fn write(contents: &str) -> io::Result<PathBuf> {
    let dir = Paths::from_env()
        .map_err(|error| io::Error::other(error.to_string()))?
        .state_dir
        .join("private");
    create_private_dir(&dir)?;
    let mut written = WRITTEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = dir.join(format!("{}-{}.json", std::process::id(), written.len()));
    // Left behind by a process that died with this id; this process never reuses a name.
    let _ = fs::remove_file(&path);
    let mut file = create_private_file(&path)?;
    written.push(path.clone());
    file.write_all(contents.as_bytes())?;
    Ok(path)
}

/// Whether this process wrote a file the CLI still needs, so it has to outlive the CLI to remove it.
pub fn held() -> bool {
    !WRITTEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_empty()
}

pub fn remove_all() {
    let mut written = WRITTEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for path in written.drain(..) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// A folder under the user's profile is private to the user by default.
#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}
