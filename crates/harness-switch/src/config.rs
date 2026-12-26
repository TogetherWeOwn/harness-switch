use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::adapter::Adapter;
use crate::clock;
use crate::rank::{Rules, Strategy};
use crate::usage::AccountId;

pub const DEFAULT_ACCOUNT: &str = "default";

/// How long after its last activity `status` counts a session as active: Claude Code's prompt-cache lifetime on a
/// subscription.
pub const DEFAULT_STICKY_SECONDS: i64 = 3600;

#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    pub id: AccountId,
    pub home: PathBuf,
    /// Lower is preferred. Default 0.
    pub priority: i64,
    /// When the subscription stops, as unix seconds. Its unspent weekly usage is lost then.
    pub ends_at: Option<i64>,
    /// No new sessions start here; sessions already on it stay.
    pub cordon: bool,
}

impl Account {
    pub(crate) fn new(id: AccountId, home: PathBuf) -> Self {
        Self {
            id,
            home,
            priority: 0,
            ends_at: None,
            cordon: false,
        }
    }

    /// Whether this is an account beside the caller's own. The home variable alone does not tell: a CLI on an added
    /// account passes that account's home on to the tools it runs.
    pub fn is_added(&self, adapter: &Adapter) -> bool {
        let own = if self.id.as_str() == DEFAULT_ACCOUNT {
            adapter.default_home()
        } else {
            (adapter.builtin_home)()
        };
        own.is_none_or(|own| same_folder_key(&own) != same_folder_key(&self.home))
    }
}

/// Everything needed to launch one CLI, parsed once from the config file and the app's account directory.
#[derive(Debug, Clone, PartialEq)]
pub struct CliSetup {
    pub binary: PathBuf,
    pub accounts: Vec<Account>,
    pub rules: Rules,
    /// Seconds after its last activity that `status` counts a session as active. It decides no pick: a session returns to
    /// its account however long it was idle.
    pub sticky_seconds: i64,
}

/// `[<cli>.accounts.<name>]` table: per-account options. Every key is optional.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountSection {
    pub priority: Option<i64>,
    /// A TOML date or date-time (`2026-12-20` or `2026-12-20T09:00:00Z`). A time without an offset is UTC.
    pub ends_at: Option<toml::value::Datetime>,
    pub cordon: Option<bool>,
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
    /// How a new session picks among accounts: `drain-soonest` (default), `most-headroom` or `fill-first`.
    pub strategy: Option<Strategy>,
    /// Seconds after its last activity that `status` counts a session as active (default 3600). Before sessions always
    /// returned to their account, it was how long they did.
    pub sticky_seconds: Option<i64>,
    /// A new session avoids an account whose short window is at least this full (0..=1, default 0.95). For Codex, and
    /// for Antigravity except `agy acp`, the weekly window counts too.
    pub new_session_max_used: Option<f64>,
    /// Session starts per account per minute before new ones prefer another account (default 4, 0 = off).
    pub storm_starts_per_minute: Option<u32>,
    /// Send a new session to an account whose short window is idle, so its countdown starts (default true).
    pub prime_idle_windows: Option<bool>,
    /// Per-account options, keyed by account name.
    pub accounts: Option<BTreeMap<String, AccountSection>>,
}

pub type Config = BTreeMap<String, CliSection>;

/// `[api]` table of the config file, read only by `harness-switch-api`. The wrapper ignores it.
/// `listen` stays text here because the wrapper itself names no socket type.
#[derive(Debug, Default, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiSection {
    /// `host:port` to listen on. Must be a loopback address. Default `127.0.0.1:8318`.
    pub listen: Option<String>,
    /// The management key clients send. Prefer `management_key_file`.
    pub management_key: Option<String>,
    /// A file of ours that holds the management key.
    pub management_key_file: Option<PathBuf>,
    /// The management UI file to serve at `/management.html`. Never downloaded.
    pub ui_path: Option<PathBuf>,
}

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
    load_file(path).map(|(config, _)| config)
}

/// How long a config file without text can be one that an editor is saving.
const SAVE: Duration = Duration::from_millis(500);

/// The text of the config file. Many editors empty the file or move it away before they write the new text. So when there is
/// none right after a change, this lets it `wait`. Else the start would go to accounts that the config leaves out.
fn read_saved(path: &Path, mut wait: impl FnMut()) -> io::Result<String> {
    let deadline = Instant::now() + SAVE;
    loop {
        let text = fs::read_to_string(path);
        let changed = match &text {
            Ok(text) if text.is_empty() => Some(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => path.parent(),
            _ => None,
        };
        let since = |path| fs::metadata(path).ok()?.modified().ok()?.elapsed().ok();
        if changed.and_then(since).is_none_or(|since| since >= SAVE) || Instant::now() >= deadline {
            return text;
        }
        wait();
    }
}

/// Both parts of the config file: the CLI tables and the `[api]` table.
pub fn load_file(path: &Path) -> Result<(Config, ApiSection), ConfigError> {
    let text = match read_saved(path, || thread::sleep(Duration::from_millis(10))) {
        Ok(text) => text,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Ok((Config::new(), ApiSection::default()));
        }
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_owned(),
                source,
            });
        }
    };
    let parse = |source| ConfigError::Parse {
        path: path.to_owned(),
        source,
    };
    let mut table: toml::Table = toml::from_str(&text).map_err(parse)?;
    let api = match table.remove("api") {
        Some(api) => api.try_into().map_err(parse)?,
        None => ApiSection::default(),
    };
    Ok((table.try_into().map_err(parse)?, api))
}

pub fn binary(adapter: &Adapter, section: Option<&CliSection>) -> PathBuf {
    section
        .and_then(|section| section.binary.clone())
        .unwrap_or_else(|| PathBuf::from(adapter.program))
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
    Ok(Account::new(AccountId::new(name), home.to_owned()))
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
                .then(|| adapter.default_home())
                .flatten()
                .map(|home| Account::new(AccountId::new(DEFAULT_ACCOUNT), home));
            default
                .into_iter()
                .chain(managed_accounts(accounts_root)?)
                .collect()
        }
    };
    let mut accounts = accounts;
    check_unique(adapter, &accounts)?;
    apply_account_options(adapter, section, &mut accounts)?;
    let defaults = Rules::default();
    let rules = Rules {
        strategy: section
            .and_then(|s| s.strategy)
            .unwrap_or(defaults.strategy),
        new_session_max_used: section
            .and_then(|s| s.new_session_max_used)
            .unwrap_or(defaults.new_session_max_used),
        // `status` ranks with this one. A launch sets its own, by its arguments.
        needs_week_room: adapter.switching.is_none(),
        storm_starts_per_minute: section
            .and_then(|s| s.storm_starts_per_minute)
            .unwrap_or(defaults.storm_starts_per_minute),
        // Only a CLI whose own sessions report usage and stay on their account can show that a primed window started.
        prime_idle_windows: adapter.switching.is_some()
            && !adapter.check.reports_usage
            && section
                .and_then(|s| s.prime_idle_windows)
                .unwrap_or(defaults.prime_idle_windows),
    };
    if !(0.0..=1.0).contains(&rules.new_session_max_used) {
        return Err(invalid(
            adapter,
            "new_session_max_used must be between 0 and 1",
        ));
    }
    let sticky_seconds = section
        .and_then(|s| s.sticky_seconds)
        .unwrap_or(DEFAULT_STICKY_SECONDS);
    if sticky_seconds < 0 {
        return Err(invalid(adapter, "sticky_seconds must not be negative"));
    }
    Ok(CliSetup {
        binary: binary(adapter, section),
        accounts,
        rules,
        sticky_seconds,
    })
}

fn invalid(adapter: &Adapter, reason: &str) -> ConfigError {
    ConfigError::Invalid(format!("[{}] {reason}", adapter.name))
}

fn apply_account_options(
    adapter: &Adapter,
    section: Option<&CliSection>,
    accounts: &mut [Account],
) -> Result<(), ConfigError> {
    let Some(options) = section.and_then(|s| s.accounts.as_ref()) else {
        return Ok(());
    };
    for (name, option) in options {
        let account = accounts
            .iter_mut()
            .find(|account| account.id.as_str() == name)
            .ok_or_else(|| invalid(adapter, &format!("options for unknown account `{name}`")))?;
        account.priority = option.priority.unwrap_or(0);
        account.cordon = option.cordon.unwrap_or(false);
        account.ends_at = option
            .ends_at
            .as_ref()
            .map(|when| {
                unix_seconds(when)
                    .ok_or_else(|| invalid(adapter, &format!("`{name}` ends_at needs a date")))
            })
            .transpose()?;
    }
    Ok(())
}

pub(crate) fn unix_seconds(when: &toml::value::Datetime) -> Option<i64> {
    let date = when.date?;
    let midnight = clock::unix_from_date(date.year.into(), date.month.into(), date.day.into());
    let time = when.time.map_or(0, |time| {
        i64::from(time.hour) * 3600
            + i64::from(time.minute) * 60
            + i64::from(time.second.unwrap_or(0))
    });
    let offset = match when.offset {
        Some(toml::value::Offset::Custom { minutes }) => i64::from(minutes) * 60,
        _ => 0,
    };
    Some(midnight + time - offset)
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
        let folder = same_folder_key(&account.home);
        if let Some(earlier) = accounts[..i]
            .iter()
            .find(|earlier| same_folder_key(&earlier.home) == folder)
        {
            return Err(ConfigError::Invalid(format!(
                "{} accounts `{}` and `{}` are the same folder, so they would share one sign-in",
                adapter.name, earlier.id, account.id
            )));
        }
    }
    Ok(())
}

pub fn same_folder(one: &Path, other: &Path) -> bool {
    same_folder_key(one) == same_folder_key(other)
}

fn same_folder_key(home: &Path) -> PathBuf {
    fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude;
    use crate::scratch::Scratch;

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

    #[cfg(unix)]
    #[test]
    fn two_homes_that_are_one_folder_are_rejected() {
        let dir = Scratch::new("config-alias");
        fs::create_dir_all(dir.join("work")).expect("home");
        std::os::unix::fs::symlink(dir.join("work"), dir.join("alias")).expect("link");
        let section = section(&format!(
            "[claude]\nhomes = ['{}', '{}']",
            dir.join("work").display(),
            dir.join("alias").display()
        ));
        let err = resolve(&claude::ADAPTER, Some(&section), Path::new("/nowhere"))
            .expect_err("one folder");
        assert!(matches!(err, ConfigError::Invalid(text) if text.contains("same folder")));
    }

    #[test]
    fn a_config_file_that_is_being_saved_is_read_once_its_text_is_there() {
        let dir = Scratch::new("config-save");
        fs::create_dir_all(&*dir).expect("mkdir");
        let file = dir.join("config.toml");
        let text = "[claude]\ndefault_account = false\n";
        let save = || fs::write(&file, text).expect("save");
        assert_eq!(read_saved(&file, save).expect("moved away"), text);
        fs::write(&file, "").expect("empty");
        assert_eq!(read_saved(&file, save).expect("emptied"), text);

        let empty = fs::File::create(&file).expect("empty");
        let earlier = std::time::SystemTime::now() - 2 * SAVE;
        empty.set_modified(earlier).expect("an earlier change");
        let waits = || panic!("nobody is saving it");
        assert_eq!(read_saved(&file, waits).expect("left empty"), "");
        assert!(read_saved(&dir.join("none/config.toml"), waits).is_err());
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
    fn the_api_table_is_not_a_cli_and_is_parsed_on_its_own() {
        let dir = Scratch::new("config-api");
        fs::create_dir_all(&*dir).expect("mkdir");
        let file = dir.join("config.toml");
        fs::write(
            &file,
            "[claude]\nhomes = ['/h/a']\n[api]\nlisten = '127.0.0.1:9'\nui_path = '/ui.html'\n",
        )
        .expect("write");
        let (config, api) = load_file(&file).expect("load");
        assert_eq!(config.len(), 1);
        assert_eq!(api.listen.as_deref(), Some("127.0.0.1:9"));
        assert_eq!(api.ui_path, Some(PathBuf::from("/ui.html")));
        assert!(load(&file).expect("wrapper view").contains_key("claude"));
        fs::write(&file, "[api]\nlistn = '1'\n").expect("write");
        assert!(load_file(&file).is_err());
    }

    #[test]
    fn only_claude_primes_idle_windows() {
        let primes = |adapter| {
            let section = section("[claude]\nhomes = ['/h/a']\nprime_idle_windows = true");
            let setup = resolve(adapter, Some(&section), Path::new("/nowhere")).expect("setup");
            setup.rules.prime_idle_windows
        };
        assert!(primes(&claude::ADAPTER));
        assert!(!primes(&crate::codex::ADAPTER));
        assert!(!primes(&crate::antigravity::ADAPTER));
    }

    #[test]
    fn picking_options_and_account_options_are_read_and_checked() {
        let section = section(
            r#"[claude]
homes = ["/h/a", "/h/b"]
strategy = "most-headroom"
sticky_seconds = 300
new_session_max_used = 0.9
storm_starts_per_minute = 0
[claude.accounts.b]
priority = 2
ends_at = 2026-12-20
cordon = true
[claude.accounts.a]
ends_at = 2026-12-20T09:00:00+01:00"#,
        );
        let setup =
            resolve(&claude::ADAPTER, Some(&section), Path::new("/nowhere")).expect("setup");
        assert_eq!(setup.rules.strategy, Strategy::MostHeadroom);
        assert_eq!(setup.sticky_seconds, 300);
        assert_eq!(setup.rules.new_session_max_used, 0.9);
        assert_eq!(setup.rules.storm_starts_per_minute, 0);
        let b = &setup.accounts[1];
        assert_eq!((b.priority, b.cordon), (2, true));
        assert_eq!(
            b.ends_at.map(clock::rfc3339).as_deref(),
            Some("2026-12-20T00:00:00Z")
        );
        assert_eq!(
            setup.accounts[0].ends_at.map(clock::rfc3339).as_deref(),
            Some("2026-12-20T08:00:00Z")
        );

        let defaults = resolve(
            &claude::ADAPTER,
            Some(&super::tests::section("[claude]\nhomes = ['/h/a']")),
            Path::new("/nowhere"),
        )
        .expect("defaults");
        assert_eq!(defaults.rules, Rules::default());
        assert_eq!(defaults.sticky_seconds, DEFAULT_STICKY_SECONDS);

        for bad in [
            "[claude]\nhomes = ['/h/a']\n[claude.accounts.typo]\npriority = 1",
            "[claude]\nhomes = ['/h/a']\nnew_session_max_used = 1.5",
            "[claude]\nhomes = ['/h/a']\nsticky_seconds = -1",
        ] {
            let parsed = super::tests::section(bad);
            assert!(
                resolve(&claude::ADAPTER, Some(&parsed), Path::new("/nowhere")).is_err(),
                "{bad}"
            );
        }
        let bad_strategy: Result<Config, _> = toml::from_str("[claude]\nstrategy = 'random'");
        assert!(bad_strategy.is_err());
    }

    #[test]
    fn missing_config_file_is_an_empty_config() {
        let config = load(Path::new("/definitely/not/here.toml")).expect("empty");
        assert!(config.is_empty());
    }
}
