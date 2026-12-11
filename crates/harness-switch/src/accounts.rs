use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::adapter::Adapter;
use crate::config::{CliSetup, DEFAULT_ACCOUNT};
use crate::paths::Paths;
use crate::proc;

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name != DEFAULT_ACCOUNT
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

#[cfg(unix)]
fn link_dir(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// A junction needs no privilege, unlike a Windows symlink.
#[cfg(windows)]
fn link_dir(target: &Path, link: &Path) -> io::Result<()> {
    junction::create(target, link)
}

/// Every account links a session directory to one place: where the other accounts already link it, else the CLI's
/// built-in home, so sessions also move to and from the default account. Never the caller's home variable, which
/// differs between a terminal, T3 Code and a bot.
fn share_dirs(adapter: &Adapter, paths: &Paths, home: &Path) -> io::Result<()> {
    let root = paths.accounts_root(adapter.name);
    for dir in adapter.shared_dirs {
        let link = home.join(dir);
        match fs::symlink_metadata(&link) {
            Ok(_) => continue,
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            Err(_) => {}
        }
        let target = linked_by_another_account(&root, dir).unwrap_or_else(|| {
            (adapter.builtin_home)()
                .map_or_else(|| paths.shared_dir(adapter.name, dir), |h| h.join(dir))
        });
        fs::create_dir_all(&target)?;
        link_dir(&target, &link)?;
    }
    Ok(())
}

fn linked_by_another_account(root: &Path, dir: &str) -> Option<PathBuf> {
    let mut homes: Vec<_> = fs::read_dir(root)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    homes.sort();
    homes.into_iter().find_map(|home| {
        let link = home.join(dir);
        let is_link = fs::symlink_metadata(&link).ok()?.file_type().is_symlink();
        is_link.then(|| fs::canonicalize(&link).ok()).flatten()
    })
}

/// Creates `<data>/accounts/<cli>/<name>/`, shares the session directories with every other account,
/// then runs the CLI's own login with its home set to the new account. Returns the login's exit code.
/// Running it again for the same name repeats the login.
pub fn add(adapter: &Adapter, paths: &Paths, binary: &Path, name: &str) -> Result<i32, String> {
    if !valid_name(name) {
        return Err(format!(
            "invalid account name `{name}`: use letters, digits, `-`, `_` or `.`, and not `{DEFAULT_ACCOUNT}`"
        ));
    }
    let home = paths.accounts_root(adapter.name).join(name);
    fs::create_dir_all(&home).map_err(|e| format!("cannot create {}: {e}", home.display()))?;
    share_dirs(adapter, paths, &home)
        .map_err(|e| format!("cannot link shared directories: {e}"))?;
    eprintln!("harness-switch: account {name} at {}", home.display());
    let login: Vec<OsString> = adapter.login_args.iter().map(OsString::from).collect();
    let status = adapter
        .command(binary, &home, &login)?
        .status()
        .map_err(|e| format!("cannot start {}: {e}", binary.display()))?;
    Ok(proc::exit_code(status))
}

pub fn list(setup: &CliSetup) -> String {
    setup
        .accounts
        .iter()
        .map(|account| format!("{}\t{}\n", account.id, account.home.display()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_names_are_safe_path_components() {
        assert!(valid_name("work"));
        assert!(valid_name("rick_2.test-1"));
        for bad in ["", ".hidden", "a/b", "a\\b", "..", "default", "sp ace"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
