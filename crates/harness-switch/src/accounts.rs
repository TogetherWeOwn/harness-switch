use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::adapter::Adapter;
use crate::config::{Account, CliSetup, DEFAULT_ACCOUNT};
use crate::paths::Paths;
use crate::proc;
use crate::store::Store;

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

#[cfg(unix)]
fn link_file(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Windows has no file junction, so a file link needs Developer Mode or an administrator.
#[cfg(windows)]
fn link_file(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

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

/// Links each of the caller's config entries that `home` lacks, so a start there changes only the sign-in. The caller
/// is the CLI's built-in home, the folder the shared directories link to as well. An entry the home already has is
/// kept, except a folder in which the CLI put only its bundled `.system` skills, which is replaced by the link.
fn link_caller_config(adapter: &Adapter, home: &Path) -> io::Result<()> {
    let Some(caller) = (adapter.builtin_home)() else {
        return Ok(());
    };
    for name in adapter.caller_config {
        let target = caller.join(name);
        let Ok(found) = fs::metadata(&target) else {
            continue;
        };
        let link = home.join(name);
        match fs::symlink_metadata(&link) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(own) if own.is_dir() && only_bundled_skills(&link) => fs::remove_dir_all(&link)?,
            Ok(_) => continue,
        }
        if found.is_dir() {
            link_dir(&target, &link)?;
        } else {
            link_file(&target, &link)?;
        }
    }
    Ok(())
}

fn only_bundled_skills(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        let names: Vec<_> = entries
            .filter_map(|entry| Some(entry.ok()?.file_name()))
            .collect();
        names == [".system"]
    })
}

/// Before a start on an added account, links the caller's config entries it lacks. A home made by an older
/// harness-switch is repaired here, with no new sign-in. A failure leaves the start as it was and says so.
pub fn prepare(adapter: &Adapter, account: &Account) {
    if adapter.caller_config.is_empty() || account.id.as_str() == DEFAULT_ACCOUNT {
        return;
    }
    let caller = (adapter.builtin_home)().and_then(|home| fs::canonicalize(home).ok());
    if caller.is_some() && fs::canonicalize(&account.home).ok() == caller {
        return;
    }
    if let Err(error) = link_caller_config(adapter, &account.home) {
        eprintln!(
            "harness-switch: cannot link your {} config into account {}: {error}",
            adapter.name, account.id
        );
    }
}

/// Creates `<data>/accounts/<cli>/<name>/`, shares the session directories with every other account,
/// links the caller's config entries, then runs the CLI's own login with its home set to the new account. Returns the login's exit code.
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
    link_caller_config(adapter, &home).map_err(|e| format!("cannot link your config: {e}"))?;
    eprintln!("harness-switch: account {name} at {}", home.display());
    let login: Vec<OsString> = adapter.login_args.iter().map(OsString::from).collect();
    let status = adapter
        .command(binary, &home, &login)?
        .status()
        .map_err(|e| format!("cannot start {}: {e}", binary.display()))?;
    Ok(proc::exit_code(status))
}

/// One line per account: `<name>\t<home>`, then after a tab, comma-separated, `disabled` when the user took it out with
/// `account disable`, `provider-disabled` when its provider did and `signed-out` when its sign-in is gone.
pub fn list(setup: &CliSetup, store: &Store) -> String {
    setup
        .accounts
        .iter()
        .map(|account| {
            let usage = store.load(&account.id);
            let flags: Vec<_> = [
                (usage.disabled_by_user, "disabled"),
                (usage.disabled_at.is_some(), "provider-disabled"),
                (usage.signed_out_at.is_some(), "signed-out"),
            ]
            .into_iter()
            .filter_map(|(on, flag)| on.then_some(flag))
            .collect();
            let flags = match flags.is_empty() {
                true => String::new(),
                false => format!("\t{}", flags.join(",")),
            };
            format!("{}\t{}{flags}\n", account.id, account.home.display())
        })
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
