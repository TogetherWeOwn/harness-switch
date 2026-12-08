//! `api-call`, answered from recorded usage. Upstream forwards the request to a vendor with the account's
//! token; we forward nothing. A usage read (`GET`, URL path ending in `/usage`) gets the body that
//! vendor's usage endpoint would return, built from the wrapper's own usage files. Everything else is refused.
//!
//! Only `method`, `url` and the account index are read from the request. `header` and `data` are never
//! inspected, so a `$TOKEN$` placeholder in them is never resolved and no token is ever needed.

use harness_switch::clock::rfc3339;
use harness_switch::usage::Usage;
use serde_json::{Map, Value, json};

/// The account index of a request we can answer: a `GET` whose URL path ends in `/usage`. The host is
/// never looked at, and the CLI of the account (not the URL) decides which body shape comes back.
pub fn usage_read(body: &[u8]) -> Option<String> {
    let request: Value = serde_json::from_slice(body).ok()?;
    if !request["method"]
        .as_str()?
        .trim()
        .eq_ignore_ascii_case("GET")
    {
        return None;
    }
    let url = request["url"].as_str()?.trim();
    let path = url.split(['?', '#']).next().unwrap_or_default();
    if !path.ends_with("/usage") {
        return None;
    }
    ["auth_index", "authIndex", "AuthIndex"]
        .iter()
        .filter_map(|key| request[*key].as_str())
        .map(str::trim)
        .find(|index| !index.is_empty())
        .map(str::to_owned)
}

/// Percent used, 0 to 100, with two decimals.
fn percent(used: f64) -> f64 {
    (used.clamp(0.0, 1.0) * 10_000.0).round() / 100.0
}

/// A window that has not reset yet reports its recorded use. One that has reset reports zero and no reset
/// time, because the recorded use belongs to the window that ended.
fn window(usage: &Usage, name: &str, now: i64) -> Option<(f64, Option<i64>)> {
    let recorded = usage.windows.get(name)?;
    Some(if recorded.resets_at > now {
        (percent(recorded.used), Some(recorded.resets_at))
    } else {
        (0.0, None)
    })
}

/// The body of the account's CLI usage endpoint, or `None` for a CLI that has none.
pub fn usage_body(cli: &str, usage: &Usage, now: i64) -> Option<Value> {
    match cli {
        // Both keys of a window are always present: the reader requires `resets_at`, null when unknown.
        "claude" => {
            let mut body = Map::new();
            for name in ["five_hour", "seven_day"] {
                if let Some((used, resets_at)) = window(usage, name, now) {
                    body.insert(
                        name.to_owned(),
                        json!({"utilization": used, "resets_at": resets_at.map(rfc3339)}),
                    );
                }
            }
            Some(Value::Object(body))
        }
        "codex" => {
            let mut limit = Map::new();
            for (name, key) in [
                ("primary", "primary_window"),
                ("secondary", "secondary_window"),
            ] {
                if let Some((used, resets_at)) = window(usage, name, now) {
                    let mut entry = json!({"used_percent": used});
                    if let Some(at) = resets_at {
                        entry["reset_at"] = json!(at);
                    }
                    limit.insert(key.to_owned(), entry);
                }
            }
            Some(json!({"rate_limit": limit}))
        }
        _ => None,
    }
}

/// The reply shape upstream uses: the vendor's status, headers and body, the body as a JSON string.
pub fn reply(body: &Value) -> Value {
    json!({
        "status_code": 200,
        "header": {"Content-Type": ["application/json"]},
        "body": body.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_switch::usage::Window;

    fn usage(windows: &[(&str, f64, i64)]) -> Usage {
        Usage {
            windows: windows
                .iter()
                .map(|&(name, used, resets_at)| (name.to_owned(), Window { used, resets_at }))
                .collect(),
            ..Usage::default()
        }
    }

    fn read(request: Value) -> Option<String> {
        usage_read(request.to_string().as_bytes())
    }

    #[test]
    fn a_get_on_a_usage_path_names_its_account() {
        let url = "https://host.invalid/v1/usage?x=1#frag";
        assert_eq!(
            read(json!({"auth_index": "a1", "method": "get", "url": url})),
            Some("a1".to_owned())
        );
        assert_eq!(
            read(json!({"authIndex": "a2", "method": "GET", "url": url})),
            Some("a2".to_owned())
        );
    }

    #[test]
    fn anything_else_is_not_a_usage_read() {
        let get = json!({"auth_index": "a", "method": "GET", "url": "https://h.invalid/usage"});
        assert_eq!(read(get.clone()), Some("a".to_owned()));
        for (field, value) in [
            ("method", json!("POST")),
            ("method", json!(null)),
            ("url", json!("https://h.invalid/credits")),
            ("url", json!("https://h.invalid/x?next=/usage")),
            ("url", json!("https://h.invalid/usage/consume")),
            ("auth_index", json!("")),
            ("auth_index", json!(7)),
        ] {
            let mut request = get.clone();
            request[field] = value;
            assert_eq!(read(request), None, "{field}");
        }
        assert_eq!(usage_read(b""), None);
        assert_eq!(usage_read(b"[1]"), None);
        assert_eq!(usage_read(b"{\"method\":\"GET\""), None);
    }

    #[test]
    fn claude_windows_are_percentages_with_rfc3339_resets() {
        let usage = usage(&[
            ("five_hour", 0.42, 1_796_693_400),
            ("seven_day", 0.53, 1_797_035_400),
        ]);
        let body = usage_body("claude", &usage, 1_796_689_800).expect("claude body");
        assert_eq!(
            body,
            json!({
                "five_hour": {"utilization": 42.0, "resets_at": "2026-12-08T01:30:00Z"},
                "seven_day": {"utilization": 53.0, "resets_at": "2026-12-12T00:30:00Z"},
            })
        );
    }

    #[test]
    fn a_window_that_was_never_recorded_is_left_out() {
        let body = usage_body("claude", &usage(&[("five_hour", 0.1, 500)]), 100).expect("body");
        assert!(body.get("seven_day").is_none());
        assert_eq!(usage_body("claude", &usage(&[]), 100), Some(json!({})));
        assert_eq!(
            usage_body("codex", &usage(&[]), 100),
            Some(json!({"rate_limit": {}}))
        );
    }

    #[test]
    fn a_window_that_has_reset_reports_zero_and_no_reset_time() {
        let usage = usage(&[
            ("five_hour", 0.9, 100),
            ("seven_day", 0.5, 101),
            ("primary", 0.9, 100),
        ]);
        let claude = usage_body("claude", &usage, 100).expect("claude body");
        assert_eq!(
            claude["five_hour"],
            json!({"utilization": 0.0, "resets_at": null})
        );
        assert_eq!(claude["seven_day"]["utilization"], 50.0);
        let codex = usage_body("codex", &usage, 100).expect("codex body");
        assert_eq!(
            codex["rate_limit"]["primary_window"],
            json!({"used_percent": 0.0})
        );
    }

    #[test]
    fn codex_windows_are_percentages_with_unix_resets() {
        let usage = usage(&[("primary", 0.73, 500), ("secondary", 1.4, 900)]);
        let body = usage_body("codex", &usage, 100).expect("codex body");
        assert_eq!(
            body,
            json!({"rate_limit": {
                "primary_window": {"used_percent": 73.0, "reset_at": 500},
                "secondary_window": {"used_percent": 100.0, "reset_at": 900},
            }})
        );
    }

    #[test]
    fn a_cli_without_a_usage_shape_has_no_body() {
        assert_eq!(usage_body("antigravity", &usage(&[]), 100), None);
    }

    #[test]
    fn the_body_travels_as_a_json_string() {
        let reply = reply(&json!({"five_hour": null}));
        assert_eq!(reply["status_code"], 200);
        assert_eq!(reply["body"], "{\"five_hour\":null}");
    }
}
