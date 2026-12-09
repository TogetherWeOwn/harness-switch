use std::fmt;
use std::path::PathBuf;

use directories::ProjectDirs;

pub const CONFIG_ENV: &str = "HARNESS_SWITCH_CONFIG";
pub const DATA_ENV: &str = "HARNESS_SWITCH_DATA_DIR";
pub const STATE_ENV: &str = "HARNESS_SWITCH_STATE_DIR";

/// Where the wrapper keeps its own files. None of these is ever inside an account home.
#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
}

#[derive(Debug, Default)]
pub struct Overrides {
    pub config_file: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug)]
pub struct NoHomeDir;

impl fmt::Display for NoHomeDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot find a home directory; set {CONFIG_ENV}, {DATA_ENV} and {STATE_ENV}"
        )
    }
}

impl Overrides {
    pub fn from_env() -> Self {
        let var = |name| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        Self {
            config_file: var(CONFIG_ENV),
            data_dir: var(DATA_ENV),
            state_dir: var(STATE_ENV),
        }
    }
}

impl Paths {
    pub fn from_env() -> Result<Self, NoHomeDir> {
        Self::resolve(Overrides::from_env())
    }

    pub fn resolve(overrides: Overrides) -> Result<Self, NoHomeDir> {
        let dirs = ProjectDirs::from("", "", "harness-switch");
        let from_dirs =
            |pick: fn(&ProjectDirs) -> PathBuf| dirs.as_ref().map(pick).ok_or(NoHomeDir);
        let config_file = match overrides.config_file {
            Some(file) => file,
            None => from_dirs(|d| d.config_dir().join("config.toml"))?,
        };
        let data_dir = match overrides.data_dir {
            Some(dir) => dir,
            None => from_dirs(|d| d.data_dir().to_path_buf())?,
        };
        let state_dir = match overrides.state_dir {
            Some(dir) => dir,
            // Only Linux has a dedicated state dir; elsewhere local app data is the right place.
            None => from_dirs(|d| {
                d.state_dir()
                    .unwrap_or_else(|| d.data_local_dir())
                    .to_path_buf()
            })?,
        };
        Ok(Self {
            config_file,
            data_dir,
            state_dir,
        })
    }

    /// App-managed account homes for one CLI: `<data>/accounts/<cli>/<name>/`.
    pub fn accounts_root(&self, cli: &str) -> PathBuf {
        self.data_dir.join("accounts").join(cli)
    }

    /// Target of a shared directory link: `<data>/shared/<cli>/<dir>`.
    pub fn shared_dir(&self, cli: &str, dir: &str) -> PathBuf {
        self.data_dir.join("shared").join(cli).join(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_win_and_app_dirs_hang_off_the_data_dir() {
        let paths = Paths::resolve(Overrides {
            config_file: Some("/c/config.toml".into()),
            data_dir: Some("/d".into()),
            state_dir: Some("/s".into()),
        })
        .expect("paths");
        assert_eq!(paths.config_file, PathBuf::from("/c/config.toml"));
        assert_eq!(
            paths.accounts_root("claude"),
            PathBuf::from("/d/accounts/claude")
        );
        assert_eq!(
            paths.shared_dir("claude", "projects"),
            PathBuf::from("/d/shared/claude/projects")
        );
        assert_eq!(paths.state_dir, PathBuf::from("/s"));
    }
}
