use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::adapter::Adapter;
use crate::usage::AccountId;

pub const DEFAULT_ACCOUNT: &str = "default";

#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    pub id: AccountId,
    pub home: PathBuf,
}

/// Everything needed to launch one CLI, parsed once from the config file and the app's account directory.
#[derive(Debug, Clone, PartialEq)]
pub struct CliSetup {
    pub binary: PathBuf,
    pub accounts: Vec<Account>,
}

/// `[<cli>]` table of the config file. Every key is optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliSection {
    pub binary: Option<PathBuf>,
    /// Explicit homes. When set they replace the default and app-managed accounts.
    pub homes: Option<Vec<PathBuf>>,
    /// Set to false to leave the CLI's own default home out of the pool.
    pub default_account: Option<bool>,
}

pub type Config = BTreeMap<String, CliSection>;

#[derive(Debug)]
pub enum ConfigError {
    Read {
        path: PathBuf,
        source: io::Error,
    },
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    Invalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "cannot read {}: {source}", path.display()),
            Self::Parse { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Invalid(reason) => f.write_str(reason),
        }
    }
}

/// A missing config file is an empty config.
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Config::new()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_owned(),
                source,
            });
        }
    };
    toml::from_str(&text).map_err(|source| ConfigError::Parse {
        path: path.to_owned(),
        source,
    })
}

pub fn binary(adapter: &Adapter, section: Option<&CliSection>) -> PathBuf {
    section
        .and_then(|section| section.binary.clone())
        .unwrap_or_else(|| PathBuf::from(adapter.name))
}

fn account_from_home(home: &Path) -> Result<Account, ConfigError> {
    let name = home
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            ConfigError::Invalid(format!(
                "home `{}` has no usable directory name",
                home.display()
            ))
        })?;
    Ok(Account {
        id: AccountId::new(name),
        home: home.to_owned(),
    })
}

fn managed_accounts(root: &Path) -> Result<Vec<Account>, ConfigError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: root.to_owned(),
                source,
            });
        }
    };
    let mut accounts = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| ConfigError::Read {
            path: root.to_owned(),
            source,
        })?;
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            accounts.push(account_from_home(&entry.path())?);
        }
    }
    accounts.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(accounts)
}

pub fn resolve(
    adapter: &Adapter,
    section: Option<&CliSection>,
    accounts_root: &Path,
) -> Result<CliSetup, ConfigError> {
    let explicit = section.and_then(|section| section.homes.as_ref());
    let accounts = match explicit {
        Some(homes) => homes
            .iter()
            .map(|home| account_from_home(home))
            .collect::<Result<Vec<_>, _>>()?,
        None => {
            let use_default = section.and_then(|s| s.default_account).unwrap_or(true);
            let default = use_default
                .then(|| (adapter.default_home)())
                .flatten()
                .map(|home| Account {
                    id: AccountId::new(DEFAULT_ACCOUNT),
                    home,
                });
            default
                .into_iter()
                .chain(managed_accounts(accounts_root)?)
                .collect()
        }
    };
    check_unique(adapter, &accounts)?;
    Ok(CliSetup {
        binary: binary(adapter, section),
        accounts,
    })
}

fn check_unique(adapter: &Adapter, accounts: &[Account]) -> Result<(), ConfigError> {
    if accounts.is_empty() {
        return Err(ConfigError::Invalid(format!(
            "no {name} accounts; run `harness-switch account add {name} <name>`",
            name = adapter.name
        )));
    }
    for (i, account) in accounts.iter().enumerate() {
        if accounts[..i].iter().any(|earlier| earlier.id == account.id) {
            return Err(ConfigError::Invalid(format!(
                "two {} accounts are both named `{}`",
                adapter.name, account.id
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude;

    fn section(text: &str) -> CliSection {
        let mut config: Config = toml::from_str(text).expect("config");
        config.remove("claude").expect("claude section")
    }

    fn ids(setup: &CliSetup) -> Vec<&str> {
        setup.accounts.iter().map(|a| a.id.as_str()).collect()
    }

    #[test]
    fn explicit_homes_replace_everything_and_keep_their_order() {
        let section = section(
            r#"[claude]
binary = "/bin/claude"
homes = ["/h/second", "/h/first"]"#,
        );
        let setup =
            resolve(&claude::ADAPTER, Some(&section), Path::new("/nowhere")).expect("setup");
        assert_eq!(ids(&setup), ["second", "first"]);
        assert_eq!(setup.binary, PathBuf::from("/bin/claude"));
    }

    #[test]
    fn explicit_homes_with_the_same_name_are_rejected() {
        let section = section(
            r#"[claude]
homes = ["/a/x", "/b/x"]"#,
        );
        let err = resolve(&claude::ADAPTER, Some(&section), Path::new("/nowhere"))
            .expect_err("duplicate");
        assert!(matches!(err, ConfigError::Invalid(_)));
    }

    #[test]
    fn binary_defaults_to_the_cli_name() {
        assert_eq!(binary(&claude::ADAPTER, None), PathBuf::from("claude"));
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let parsed: Result<Config, _> = toml::from_str("[claude]\nhomez = []");
        assert!(parsed.is_err());
    }

    #[test]
    fn missing_config_file_is_an_empty_config() {
        let config = load(Path::new("/definitely/not/here.toml")).expect("empty");
        assert!(config.is_empty());
    }
}
