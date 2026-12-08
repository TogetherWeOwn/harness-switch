//! Listen address, management key and UI file, from the config file's `[api]` table and flags (flags win).

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;

use harness_switch::config::ApiSection;

/// Not 8317: that is where CLIProxyAPI itself listens, and this binary must never collide with it.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8318";

#[derive(Debug, Default)]
pub struct Flags {
    pub listen: Option<String>,
    pub management_key_file: Option<PathBuf>,
    pub ui_path: Option<PathBuf>,
}

#[derive(Debug, PartialEq)]
pub struct Settings {
    pub listen: SocketAddr,
    pub key: Option<String>,
    pub ui_path: Option<PathBuf>,
}

fn listen_addr(text: &str) -> Result<SocketAddr, String> {
    // A literal address only: a hostname would need a lookup, and the answer could be a non-loopback one.
    let addr: SocketAddr = text.parse().map_err(|_| {
        format!("listen address `{text}` is not a literal host:port such as {DEFAULT_LISTEN}")
    })?;
    if !addr.ip().to_canonical().is_loopback() {
        return Err(format!(
            "listen address `{text}` is not a loopback address; the usage API serves this machine only"
        ));
    }
    Ok(addr)
}

fn ui_path(path: PathBuf) -> Result<PathBuf, String> {
    let html = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        });
    if html || path.is_dir() {
        Ok(path)
    } else {
        Err(format!(
            "ui_path `{}` must be an .html file (or a directory that holds management.html)",
            path.display()
        ))
    }
}

pub fn resolve(section: &ApiSection, flags: Flags) -> Result<Settings, String> {
    let listen = flags
        .listen
        .or_else(|| section.listen.clone())
        .unwrap_or_else(|| DEFAULT_LISTEN.to_owned());
    let key_file = flags
        .management_key_file
        .or_else(|| section.management_key_file.clone());
    let key = match key_file {
        Some(file) => Some(fs::read_to_string(&file).map_err(|error| {
            format!(
                "cannot read the management key file {}: {error}",
                file.display()
            )
        })?),
        None => section.management_key.clone(),
    }
    .map(|key| key.trim().to_owned())
    .filter(|key| !key.is_empty());
    let ui_path = flags
        .ui_path
        .or_else(|| section.ui_path.clone())
        .map(ui_path)
        .transpose()?;
    Ok(Settings {
        listen: listen_addr(&listen)?,
        key,
        ui_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_loopback_on_a_port_that_is_not_cliproxyapis() {
        let settings = resolve(&ApiSection::default(), Flags::default()).expect("settings");
        assert_eq!(settings.listen, "127.0.0.1:8318".parse().expect("addr"));
        assert_eq!(settings.key, None);
    }

    #[test]
    fn only_literal_loopback_addresses_are_accepted() {
        for bad in [
            "0.0.0.0:8318",
            "[::]:8318",
            "192.0.2.1:1",
            "localhost:8318",
            "8318",
        ] {
            assert!(listen_addr(bad).is_err(), "{bad}");
        }
        for good in ["127.0.0.1:0", "[::1]:8318", "127.5.5.5:9"] {
            assert!(listen_addr(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn flags_win_over_the_config_table() {
        let section = ApiSection {
            listen: Some("127.0.0.1:1".to_owned()),
            management_key: Some("  from-config\n".to_owned()),
            ..ApiSection::default()
        };
        let flags = Flags {
            listen: Some("127.0.0.1:2".to_owned()),
            ..Flags::default()
        };
        let settings = resolve(&section, flags).expect("settings");
        assert_eq!(settings.listen.port(), 2);
        assert_eq!(settings.key.as_deref(), Some("from-config"));
    }

    #[test]
    fn the_ui_path_must_look_like_a_page() {
        assert!(ui_path(PathBuf::from("/x/management.html")).is_ok());
        assert!(ui_path(PathBuf::from("/x/not-a-page.json")).is_err());
    }
}
