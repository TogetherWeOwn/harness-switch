//! Files only the user can read, written for the CLI this process starts and removed once the launch is over.
//! Each one stays share-locked while its process lives, so a later run can tell a dead run's copy and remove it.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use std::time::Duration;

use crate::paths::Paths;

static WRITTEN: Mutex<Vec<(PathBuf, File)>> = Mutex::new(Vec::new());
const SWEEP_AFTER: Duration = Duration::from_secs(60);

/// Writes `contents` to a new private file in the state folder and returns its path.
pub fn write(contents: &[u8]) -> io::Result<PathBuf> {
    let dir = Paths::from_env()
        .map_err(|error| io::Error::other(error.to_string()))?
        .state_dir
        .join("private");
    create_private_dir(&dir)?;
    static SWEPT: Once = Once::new();
    SWEPT.call_once(|| sweep(&dir));
    let mut written = WRITTEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = dir.join(format!("{}-{}.json", std::process::id(), written.len()));
    let _ = fs::remove_file(&path);
    let mut file = create_private_file(&path)?;
    if let Err(error) = file.write_all(contents).and_then(|()| file.lock_shared()) {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    written.push((path.clone(), file));
    Ok(path)
}

/// A file that an argument of a start names, with the bytes it held then, which can include a key. They stay in memory
/// until another CLI needs the file.
pub struct LaunchFile {
    /// Where the argument is.
    at: usize,
    /// What the argument holds before the path, such as `--settings=`.
    flag: &'static str,
    contents: Vec<u8>,
}

impl LaunchFile {
    /// `None` when `path` is no file. A pipe is none either: it can be read only once, and the CLI has to do that.
    pub fn read(at: usize, flag: &'static str, path: &OsStr) -> Option<Self> {
        if !fs::metadata(path).ok()?.is_file() {
            return None;
        }
        let contents = fs::read(path).ok()?;
        Some(Self { at, flag, contents })
    }

    /// Writes the file anew and makes its argument in `args` name that copy.
    pub fn restore(&self, args: &mut [OsString]) -> io::Result<()> {
        let mut arg = OsString::from(self.flag);
        arg.push(write(&self.contents)?);
        args[self.at] = arg;
        Ok(())
    }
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
    for (path, file) in written.drain(..) {
        drop(file);
        let _ = fs::remove_file(path);
    }
}

fn sweep(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
        let old = fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= SWEEP_AFTER);
        let unheld = old && File::open(&path).is_ok_and(|file| file.try_lock().is_ok());
        if unheld {
            let _ = fs::remove_file(&path);
        }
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
fn create_private_file(path: &Path) -> io::Result<File> {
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
fn create_private_file(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}
