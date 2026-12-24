//! One credential-list entry per wrapper account, in the field names CLIProxyAPI consumers read.
//!
//! Everything comes from the wrapper's config and its own usage state files. Nothing is read from inside
//! an account home, and no home path, token or email is ever emitted.

use std::collections::BTreeMap;

use harness_switch::adapter::ADAPTERS;
use harness_switch::clock::rfc3339;
use harness_switch::config::{self, Config};
use harness_switch::paths::Paths;
use harness_switch::store::Store;
use harness_switch::usage::Usage;
use serde_json::{Map, Value, json};

/// Ten-minute buckets of recent requests, as upstream reports them. We proxy nothing, so every bucket is zero.
const BUCKET_SECONDS: i64 = 600;
const BUCKET_COUNT: i64 = 20;

/// Both API generations list the same accounts; v8 adds the sign-in recovery fields.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Generation {
    V0,
    V8,
}

/// FNV-1a over the account's own id. Stable across runs and releases, and never derived from a token.
pub fn auth_index(cli: &str, account: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in format!("harness-switch:{cli}:{account}").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Time labels are UTC; the process has no timezone database.
fn recent_requests(now: i64) -> Vec<Value> {
    let current = now.div_euclid(BUCKET_SECONDS);
    (0..BUCKET_COUNT)
        .map(|age| {
            let start = (current - (BUCKET_COUNT - 1 - age)) * BUCKET_SECONDS;
            let clock = |at: i64| format!("{:02}:{:02}", at.rem_euclid(86_400) / 3600, at.rem_euclid(3600) / 60);
            json!({"time": format!("{}-{}", clock(start), clock(start + BUCKET_SECONDS)), "success": 0, "failed": 0})
        })
        .collect()
}

/// Passive quota signals for one provider, named like the response headers upstream records them from.
fn signals(cli: &str, usage: &Usage, now: i64) -> BTreeMap<String, String> {
    let mut signals = BTreeMap::new();
    let live = |window: &str| usage.windows.get(window).filter(|w| w.resets_at > now);
    match cli {
        "claude" => {
            for (window, suffix) in [("five_hour", "5h"), ("seven_day", "7d")] {
                let Some(recorded) = live(window) else {
                    continue;
                };
                let prefix = format!("Anthropic-Ratelimit-Unified-{suffix}");
                signals.insert(
                    format!("{prefix}-Utilization"),
                    recorded.used.clamp(0.0, 1.0).to_string(),
                );
                signals.insert(format!("{prefix}-Reset"), recorded.resets_at.to_string());
            }
        }
        "codex" => {
            for (window, name) in [("primary", "Primary"), ("secondary", "Secondary")] {
                let Some(recorded) = live(window) else {
                    continue;
                };
                let prefix = format!("X-Codex-{name}");
                signals.insert(
                    format!("{prefix}-Used-Percent"),
                    (recorded.used.clamp(0.0, 1.0) * 100.0).to_string(),
                );
                signals.insert(format!("{prefix}-Reset-At"), recorded.resets_at.to_string());
            }
        }
        "antigravity" => {
            for (window, suffix) in [
                ("five_hour", "5h"),
                ("seven_day", "7d"),
                ("five_hour_3p", "3p-5h"),
                ("seven_day_3p", "3p-7d"),
            ] {
                let unused = usage.windows.get(window).filter(|w| w.is_unused());
                let Some(recorded) = live(window).or(unused) else {
                    continue;
                };
                let prefix = format!("Antigravity-Quota-{suffix}");
                signals.insert(
                    format!("{prefix}-Remaining-Fraction"),
                    (1.0 - recorded.used.clamp(0.0, 1.0)).to_string(),
                );
                if !recorded.is_unused() {
                    signals.insert(format!("{prefix}-Reset"), recorded.resets_at.to_string());
                }
            }
        }
        _ => {}
    }
    signals
}

fn entry(cli: &str, account: &str, usage: &Usage, now: i64, generation: Generation) -> Value {
    let id = format!("{cli}-{account}");
    let signals = signals(cli, usage, now);
    let mut quota = Map::new();
    if !signals.is_empty() && usage.updated_at > 0 {
        quota.insert("observed_at".to_owned(), json!(rfc3339(usage.updated_at)));
    }
    quota.insert("signals".to_owned(), json!(signals));

    let blocked_until = usage.blocked_until.filter(|&until| until > now);
    // A provider disable makes the account unavailable, like a limit. The user's own disable is upstream's
    // `disabled` status, which leaves `unavailable` to say whether the account could serve.
    let disabled = usage.disabled_at.is_some();
    let signed_out = usage.signed_out_at.is_some();
    let unavailable = disabled || signed_out || blocked_until.is_some();
    let status_message = match (disabled, usage.disabled_by_user, blocked_until) {
        (true, _, _) => "disabled by the provider",
        (false, false, _) if signed_out => "signed out",
        (false, false, Some(_)) => "usage limit reached",
        _ => "",
    };
    let mut entry = json!({
        "id": id,
        "name": id,
        "auth_index": auth_index(cli, account),
        "type": cli,
        "provider": cli,
        "label": account,
        "account_type": "oauth",
        "status": match (usage.disabled_by_user, unavailable) {
            (true, _) => "disabled",
            (false, true) => "error",
            (false, false) => "active",
        },
        "status_message": status_message,
        "disabled": disabled || usage.disabled_by_user,
        "unavailable": unavailable,
        "runtime_only": true,
        "source": "memory",
        "size": 0,
        "success": 0,
        "failed": 0,
        "recent_requests": recent_requests(now),
        "quota": quota,
        "cooldowns": [],
    });
    let fields = entry.as_object_mut().expect("entry is an object");
    if let Some(until) = blocked_until {
        fields.insert("next_retry_after".to_owned(), json!(rfc3339(until)));
        fields.insert(
            "cooldowns".to_owned(),
            json!([{
                "scope": "credential",
                "reason": "credential_quota",
                "retry_at": rfc3339(until),
                "remaining_seconds": until - now,
            }]),
        );
    }
    if generation == Generation::V8 {
        fields.insert("requires_sign_in".to_owned(), json!(signed_out));
        fields.insert("renewal_state".to_owned(), json!("awaiting_first_renewal"));
        fields.insert(
            "recovery_stage".to_owned(),
            json!(if blocked_until.is_some() {
                "quota_blocked"
            } else {
                "loaded"
            }),
        );
        fields.insert("quota_blocked".to_owned(), json!(blocked_until.is_some()));
        fields.insert("adopted".to_owned(), json!(false));
        fields.insert("inference_verified".to_owned(), json!(false));
        fields.insert("renewal_verified".to_owned(), json!(false));
    }
    entry
}

fn recorded(paths: &Paths, config: &Config) -> Vec<(&'static str, String, Usage)> {
    let mut accounts = Vec::new();
    for adapter in ADAPTERS {
        let Ok(setup) = config::resolve(
            adapter,
            config.get(adapter.name),
            &paths.accounts_root(adapter.name),
        ) else {
            continue;
        };
        let store = Store::new(&paths.state_dir, adapter.name);
        for account in &setup.accounts {
            let usage = store.load(&account.id);
            accounts.push((adapter.name, account.id.as_str().to_owned(), usage));
        }
    }
    accounts
}

/// Every account of every known CLI, sorted by lowercased name.
pub fn all(paths: &Paths, config: &Config, now: i64, generation: Generation) -> Vec<Value> {
    let mut entries: Vec<Value> = recorded(paths, config)
        .iter()
        .map(|(cli, account, usage)| entry(cli, account, usage, now, generation))
        .collect();
    entries.sort_by_cached_key(|entry| entry["name"].as_str().unwrap_or_default().to_lowercase());
    entries
}

/// The CLI and recorded usage of the account that `index` names.
pub fn usage_of(paths: &Paths, config: &Config, index: &str) -> Option<(&'static str, Usage)> {
    recorded(paths, config)
        .into_iter()
        .find(|(cli, account, _)| auth_index(cli, account) == index)
        .map(|(cli, _, usage)| (cli, usage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_switch::usage::Window;

    fn usage(windows: &[(&str, f64, i64)], blocked_until: Option<i64>) -> Usage {
        Usage {
            windows: windows
                .iter()
                .map(|&(name, used, resets_at)| (name.to_owned(), Window::new(used, resets_at)))
                .collect(),
            blocked_until,
            updated_at: 90,
            ..Usage::default()
        }
    }

    #[test]
    fn codex_windows_become_codex_percent_signals() {
        let usage = Usage {
            windows: [("primary".to_owned(), Window::new(0.73, 500))].into(),
            updated_at: 90,
            ..Usage::default()
        };
        let signals = signals("codex", &usage, 100);
        assert_eq!(signals["X-Codex-Primary-Used-Percent"], "73");
        assert_eq!(signals["X-Codex-Primary-Reset-At"], "500");
        assert_eq!(signals.len(), 2);
    }

    #[test]
    fn antigravity_windows_become_remaining_fractions() {
        let usage = usage(&[("five_hour", 0.25, 200), ("seven_day", 0.5, 300)], None);
        let signals = signals("antigravity", &usage, 100);
        assert_eq!(signals["Antigravity-Quota-5h-Remaining-Fraction"], "0.75");
        assert_eq!(signals["Antigravity-Quota-7d-Reset"], "300");
        assert_eq!(signals.len(), 4);
    }

    #[test]
    fn antigravitys_claude_and_gpt_limits_become_signals_and_an_unused_one_has_no_reset() {
        let usage = usage(
            &[("five_hour_3p", 0.0, 0), ("seven_day_3p", 0.75, 300)],
            None,
        );
        let signals = signals("antigravity", &usage, 100);
        let expected = [
            ("Antigravity-Quota-3p-5h-Remaining-Fraction", "1"),
            ("Antigravity-Quota-3p-7d-Remaining-Fraction", "0.25"),
            ("Antigravity-Quota-3p-7d-Reset", "300"),
        ];
        let expected = expected.map(|(name, value)| (name.to_owned(), value.to_owned()));
        assert_eq!(signals.into_iter().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn only_unreset_windows_become_signals() {
        let usage = usage(&[("five_hour", 0.42, 200), ("seven_day", 0.9, 50)], None);
        let signals = signals("claude", &usage, 100);
        assert_eq!(signals.len(), 2);
        assert_eq!(
            signals["Anthropic-Ratelimit-Unified-5h-Utilization"],
            "0.42"
        );
        assert_eq!(signals["Anthropic-Ratelimit-Unified-5h-Reset"], "200");
    }

    #[test]
    fn a_blocked_account_reports_its_cooldown() {
        let entry = entry("claude", "a", &usage(&[], Some(160)), 100, Generation::V8);
        assert_eq!(entry["unavailable"], true);
        assert_eq!(entry["quota_blocked"], true);
        assert_eq!(entry["cooldowns"][0]["remaining_seconds"], 60);
        assert_eq!(entry["quota"]["signals"], json!({}));
        assert!(entry["quota"].get("observed_at").is_none());
    }

    #[test]
    fn a_disabled_account_is_unavailable_with_no_retry_time() {
        let disabled = Usage {
            disabled_at: Some(50),
            ..usage(&[], None)
        };
        let entry = entry("antigravity", "a", &disabled, 100, Generation::V8);
        assert_eq!(entry["status"], "error");
        assert_eq!(entry["status_message"], "disabled by the provider");
        assert_eq!(entry["disabled"], true);
        assert_eq!(entry["unavailable"], true);
        assert!(entry.get("next_retry_after").is_none());
    }

    #[test]
    fn a_signed_out_account_is_unavailable_and_asks_for_a_sign_in() {
        let mut usage = usage(&[], None);
        let asks = |usage: &Usage| {
            let entry = entry("codex", "a", usage, 100, Generation::V8);
            [
                entry["unavailable"].clone(),
                entry["requires_sign_in"].clone(),
                entry["status_message"].clone(),
            ]
        };
        assert_eq!(asks(&usage), [json!(false), json!(false), json!("")]);
        usage.signed_out_at = Some(50);
        assert_eq!(
            asks(&usage),
            [json!(true), json!(true), json!("signed out")]
        );
    }

    #[test]
    fn buckets_end_with_the_current_ten_minutes() {
        let buckets = recent_requests(1_796_693_400 - 30);
        assert_eq!(buckets.len(), 20);
        assert_eq!(buckets[19]["time"], "01:20-01:30");
        assert_eq!(buckets[0]["time"], "22:10-22:20");
    }

    #[test]
    fn auth_index_is_stable_sixteen_hex() {
        let index = auth_index("claude", "work");
        assert_eq!(index.len(), 16);
        assert_eq!(index, auth_index("claude", "work"));
        assert_ne!(index, auth_index("claude", "home"));
    }
}
