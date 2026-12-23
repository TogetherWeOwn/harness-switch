//! The answer to Claude Code's `get_usage`: reads the account's own usage from it and shows the pool in it. The answer
//! repeats a window in up to three places, and all of them have to agree.

use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;

use crate::clock;
use crate::rank;
use crate::rewrite::{Line, View, entries, field, items, string, string_field};
use crate::usage::{UsageUpdate, Window};

/// The windows that the answer lists by name and that limit Claude Code. Others, such as `seven_day_cowork`, do not.
const NAMED: [&str; 4] = [
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
];

/// The lists that show a window as one of their rows.
const LISTS: [&str; 2] = ["limits", "model_scoped"];

/// The usage of the account in the `body` of an answer. `None` when `body` answers another request.
pub fn reading(body: &RawValue) -> Option<UsageUpdate> {
    let windows = places(limits(body)?).into_iter();
    Some(UsageUpdate {
        windows: windows
            .filter_map(|(name, part)| Some((name, window(part)?)))
            .collect(),
        blocked_until: None,
    })
}

fn limits(body: &RawValue) -> Option<&RawValue> {
    let mut parts = entries(body);
    parts.remove("rate_limits_available")?;
    let limits = parts.remove("rate_limits")?;
    (limits.get() != "null").then_some(limits)
}

/// Each part of `limits` that shows a window, with the name the store has for that window.
fn places(limits: &RawValue) -> Vec<(String, &RawValue)> {
    let parts = entries(limits);
    let named = NAMED
        .into_iter()
        .filter_map(|name| Some((name.to_owned(), *parts.get(name)?)));
    let rows = LISTS
        .into_iter()
        .filter_map(|list| parts.get(list))
        .flat_map(|list| items(list))
        .filter_map(|row| Some((row_name(row)?, row)));
    named.chain(rows).collect()
}

fn row_name(row: &RawValue) -> Option<String> {
    let model = match string_field(row, "kind").as_deref() {
        Some("session") => return Some("five_hour".to_owned()),
        Some("weekly_all") => return Some("seven_day".to_owned()),
        Some("weekly_scoped") => field(field(row, "scope")?, "model")?,
        Some(_) => return None,
        // Only a row of `model_scoped` has no kind.
        None => row,
    };
    let label = string_field(model, "display_name")?.to_ascii_lowercase();
    let name = format!("seven_day_{}", label.split(' ').next()?);
    rank::family(&name).is_some().then_some(name)
}

fn percent(part: &RawValue, keys: [&str; 2]) -> Option<f64> {
    keys.into_iter()
        .find_map(|key| serde_json::from_str(field(part, key)?.get()).ok())
}

fn shows_a_percent(part: &RawValue) -> bool {
    percent(part, ["utilization", "percent"]).is_some()
}

/// The window that `part` shows, in the whole percent of a `rate_limit_event`. An event rounds to the nearest one, but
/// `utilization` and `percent` are rounded up, so the pool would change between an event and an answer. A window that
/// does not run has no reset time. It counts as one that has just reset.
fn window(part: &RawValue) -> Option<Window> {
    let used = percent(part, ["utilization_precise", "percent_precise"])
        .or_else(|| percent(part, ["utilization", "percent"]))?;
    let resets_at = match field(part, "resets_at")? {
        none if none.get() == "null" => (used == 0.0).then(clock::now),
        text => clock::parse_rfc3339_utc(&string(text)?),
    }?;
    Some(Window::new(
        (used.round() / 100.0).clamp(0.0, 1.0),
        resets_at,
    ))
}

/// From what percent on a row of `limits` is a warning or critical.
#[derive(Deserialize)]
struct Meter {
    warning: f64,
    critical: f64,
}

/// A window of the pool, as the answer writes one.
struct Shown {
    percent: i64,
    precise: f64,
    resets_at: i64,
    severity: Option<&'static str>,
}

impl Shown {
    /// `percent` is rounded from the share that an event shows, so a tool that rounds the event gets the same number.
    fn new(pooled: Window, meter: Option<&Meter>) -> Self {
        let precise = (pooled.used * 10_000.0).round() / 10_000.0 * 100.0;
        let percent = precise.round();
        Self {
            percent: percent as i64,
            precise: (precise * 100.0).round() / 100.0,
            resets_at: pooled.resets_at,
            severity: meter.map(|meter| {
                if percent >= meter.critical {
                    "critical"
                } else if percent >= meter.warning {
                    "warning"
                } else {
                    "normal"
                }
            }),
        }
    }

    fn reset_text(&self) -> String {
        clock::rfc3339(self.resets_at).replace('Z', "+00:00")
    }

    /// Puts it in place of the window that `part` shows.
    fn put(&self, line: &mut Line, part: &RawValue) {
        for key in ["utilization", "percent"] {
            line.set_integer(field(part, key), self.percent);
        }
        for key in ["utilization_precise", "percent_precise"] {
            line.set_fraction(field(part, key), self.precise);
        }
        match field(part, "resets_at") {
            Some(none) if none.get() == "null" => {
                line.replace(none, json!(self.reset_text()).to_string());
            }
            text => line.set_string(text, &self.reset_text(), |old| {
                clock::parse_rfc3339_utc(old) == Some(self.resets_at)
            }),
        }
        if let Some(severity) = self.severity {
            line.set_string(field(part, "severity"), severity, |old| old == severity);
        }
    }

    fn named(&self) -> String {
        json!({
            "utilization": self.percent,
            "utilization_precise": self.precise,
            "resets_at": self.reset_text(),
        })
        .to_string()
    }

    /// A row for the window `name` in `list`, or `None` when the list does not have such windows.
    fn row(&self, list: &str, name: &str) -> Option<String> {
        let model = rank::family(name).map(|family| {
            let (first, rest) = family.split_at(1);
            first.to_ascii_uppercase() + rest
        });
        if list == "model_scoped" {
            return model.filter(|_| !NAMED.contains(&name)).map(|model| {
                json!({
                    "display_name": model,
                    "utilization": self.percent,
                    "utilization_precise": self.precise,
                    "resets_at": self.reset_text(),
                })
                .to_string()
            });
        }
        let (kind, group) = match name {
            "five_hour" => ("session", "session"),
            "seven_day" => ("weekly_all", "weekly"),
            _ => ("weekly_scoped", "weekly"),
        };
        let scope = model.map(
            |model| json!({ "model": { "display_name": model, "id": null }, "surface": null }),
        );
        let row = json!({
            "kind": kind,
            "group": group,
            "percent": self.percent,
            "percent_precise": self.precise,
            "resets_at": self.reset_text(),
            "severity": self.severity.unwrap_or("normal"),
            "is_active": false,
            "scope": scope,
        });
        Some(row.to_string())
    }
}

/// Shows the pool in the `body` of an answer. That includes a window which only other accounts have: a tool drops a
/// window the answer leaves out, so it would come and go with the account that answers.
pub fn pool(line: &mut Line, body: &RawValue, view: &View) {
    let Some(limits) = limits(body) else {
        return;
    };
    // The answer is right as it is while no other account adds to the pool. The session may have left the account that
    // gave the answer, so its own reading counts too.
    let answered = reading(body).unwrap_or_default().windows;
    let mut pooled = view.pool.windows.iter();
    if pooled.all(|(name, window)| {
        [&view.own.windows, &answered]
            .iter()
            .any(|known| known.get(name) == Some(window))
    }) {
        return;
    }
    let parts = entries(limits);
    let meter: Option<Meter> = parts
        .get("meter")
        .and_then(|meter| serde_json::from_str(meter.get()).ok());
    let places = places(limits);
    let mut added = LISTS.map(|list| (list, Vec::new()));
    for (name, &pooled) in &view.pool.windows {
        if !NAMED.contains(&name.as_str()) && rank::family(name).is_none() {
            continue;
        }
        let shown = Shown::new(pooled, meter.as_ref());
        for (_, part) in places.iter().filter(|(place, _)| place == name) {
            if shows_a_percent(part) {
                shown.put(line, part);
            }
        }
        if let Some(part) = parts.get(name.as_str())
            && !shows_a_percent(part)
        {
            line.replace(part, shown.named());
        }
        for (list, rows) in &mut added {
            let listed = |rows: &&RawValue| {
                let mut rows = items(rows).into_iter();
                rows.any(|row| row_name(row).as_ref() == Some(name))
            };
            if parts.get(*list).is_some_and(|rows| !listed(rows)) {
                rows.extend(shown.row(list, name));
            }
        }
    }
    for (list, rows) in added {
        if let Some(list) = parts.get(list) {
            line.append(list, &rows);
        }
    }
    // They split one account's week by app and by model. Nothing says how the other accounts' weeks split.
    for split in ["seven_day_breakdown", "weekly_scoped_shares"] {
        if let Some(split) = parts.get(split) {
            line.replace(split, "null".to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::claude;
    use crate::usage::{Pool, Usage};

    const ANSWER: &str = include_str!("../tests/fixtures/usage_response.json");
    const FAR: i64 = 4_102_444_800;

    fn at(used: f64, resets_at: i64) -> Window {
        Window::new(used, resets_at)
    }

    fn own(answer: &str) -> UsageUpdate {
        match (claude::ADAPTER.classify)(answer.as_bytes()) {
            crate::adapter::Signal::Response { id, usage, .. } => {
                assert_eq!(id, "u1");
                usage.expect("the usage")
            }
            other => panic!("no answer: {other:?}"),
        }
    }

    /// What the host gets of `answer`, once its reading is recorded.
    fn shown(answer: &str, pool: &[(&str, Window)]) -> String {
        let view = || View {
            pool: Pool {
                windows: pool.iter().map(|(n, w)| ((*n).to_owned(), *w)).collect(),
                all_out_until: None,
            },
            own: Usage {
                windows: own(answer).windows,
                ..Usage::default()
            },
            model: None,
            now: 0,
        };
        let changed = (claude::ADAPTER.rewrite)(answer.as_bytes(), &view);
        changed.map_or_else(
            || answer.to_owned(),
            |bytes| String::from_utf8(bytes).expect("utf-8"),
        )
    }

    fn usage_in(answer: &str) -> Value {
        let mut answer: Value = serde_json::from_str(answer).expect("json");
        answer["response"]["response"]["rate_limits"].take()
    }

    #[test]
    fn an_answer_is_a_reading_in_the_whole_percent_an_event_has() {
        let expected = [
            ("seven_day".to_owned(), at(0.8, FAR)),
            ("seven_day_fable".to_owned(), at(0.12, FAR)),
        ];
        assert_eq!(own(ANSWER).windows, expected.into());
        let without_precise = ANSWER.replace("_precise", "_other");
        assert_eq!(own(&without_precise).windows["seven_day"], at(0.81, FAR));
    }

    #[test]
    fn every_place_that_shows_a_window_shows_the_pool() {
        let pool = [
            ("seven_day", at(0.916_66, FAR - 60)),
            ("seven_day_fable", at(0.755, FAR)),
        ];
        let start = ANSWER.find(r#""seven_day_breakdown":"#).expect("a split");
        let end = ANSWER.find(r#","model_scoped""#).expect("models");
        let expected = ANSWER
            .replace(
                &ANSWER[start..end],
                r#""seven_day_breakdown":null,"weekly_scoped_shares":null"#,
            )
            .replace(
                r#""utilization":81,"resets_at":"2100-01-01T00:00:00+00:00""#,
                r#""utilization":92,"resets_at":"2099-12-31T23:59:00+00:00""#,
            )
            .replace(
                r#""percent":81,"resets_at":"2100-01-01T00:00:00+00:00","severity":"warning""#,
                r#""percent":92,"resets_at":"2099-12-31T23:59:00+00:00","severity":"critical""#,
            )
            .replace("80.3", "91.67")
            .replace(
                r#""percent":12,"resets_at":"2100-01-01T00:00:00+00:00","severity":"normal""#,
                r#""percent":76,"resets_at":"2100-01-01T00:00:00+00:00","severity":"warning""#,
            )
            .replace(r#""percent_precise":12"#, r#""percent_precise":75.5"#)
            .replace(
                r#""utilization":12,"utilization_precise":12"#,
                r#""utilization":76,"utilization_precise":75.5"#,
            );
        assert_eq!(shown(ANSWER, &pool), expected);
    }

    #[test]
    fn a_window_only_other_accounts_have_is_shown_in_every_place_too() {
        let no_model = ANSWER.replace("Fable", "Unheard of");
        let pool = [
            ("five_hour", at(0.6, FAR)),
            ("seven_day", at(0.8, FAR)),
            ("seven_day_cowork", at(1.0, FAR)),
            ("seven_day_fable", at(0.4, FAR)),
        ];
        let usage = usage_in(&shown(&no_model, &pool));
        assert_eq!(usage["five_hour"]["utilization"], 60);
        assert_eq!(usage["five_hour"]["resets_at"], "2100-01-01T00:00:00+00:00");
        let rows = |list: &str, key: &str| -> Vec<Value> {
            let rows = usage[list].as_array().expect("rows").iter();
            rows.map(|row| row[key].clone()).collect()
        };
        assert_eq!(
            rows("limits", "kind"),
            ["weekly_all", "weekly_scoped", "session", "weekly_scoped"]
        );
        assert_eq!(rows("limits", "percent"), [80, 12, 60, 40]);
        assert_eq!(
            rows("model_scoped", "display_name"),
            ["Unheard of", "Fable"]
        );
        assert_eq!(rows("model_scoped", "utilization"), [12, 40]);
        assert_eq!(usage["seven_day_cowork"], Value::Null);
    }

    #[test]
    fn an_answer_no_other_account_adds_to_keeps_every_byte() {
        let pool = [
            ("seven_day", at(0.8, FAR)),
            ("seven_day_fable", at(0.12, FAR)),
        ];
        assert_eq!(shown(ANSWER, &pool), ANSWER);
        assert_eq!(shown(ANSWER, &[]), ANSWER);
    }

    #[test]
    fn a_window_that_does_not_run_counts_as_unused_and_shows_the_pool() {
        let idle = ANSWER.replace(
            r#""five_hour":null"#,
            r#""five_hour":{"utilization":0,"resets_at":null}"#,
        );
        let window = own(&idle).windows["five_hour"];
        assert_eq!(window.used, 0.0);
        assert!((clock::now() - 60..=clock::now()).contains(&window.resets_at));
        let usage = usage_in(&shown(&idle, &[("five_hour", at(0.3, FAR))]));
        assert_eq!(
            usage["five_hour"],
            json!({"utilization": 30, "resets_at": "2100-01-01T00:00:00+00:00"})
        );
    }

    #[test]
    fn an_answer_without_plan_usage_is_no_reading() {
        for body in [
            r#"{"rate_limits_available":false,"rate_limits":null}"#,
            r#"{"rate_limits":{"seven_day":{"utilization":1,"resets_at":"2100-01-01T00:00:00Z"}}}"#,
            r#"{"commands":[]}"#,
        ] {
            let body: &RawValue = serde_json::from_str(body).expect("json");
            assert_eq!(reading(body), None);
        }
    }

    #[test]
    fn an_event_shows_the_same_window_for_the_model_as_an_answer() {
        let event = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","resetsAt":{FAR},"rateLimitType":"seven_day_overage_included","utilization":0.12}}}}"#
        );
        let signal = (claude::ADAPTER.classify)(event.as_bytes());
        let crate::adapter::Signal::Usage(update) = signal else {
            panic!("no usage: {signal:?}");
        };
        assert_eq!(update.windows["seven_day_fable"], at(0.12, FAR));
        let view = || View {
            pool: Pool {
                windows: [("seven_day_fable".to_owned(), at(0.4, FAR))].into(),
                all_out_until: None,
            },
            own: Usage::default(),
            model: None,
            now: 0,
        };
        let changed = (claude::ADAPTER.rewrite)(event.as_bytes(), &view).expect("pooled");
        assert_eq!(
            String::from_utf8(changed).expect("utf-8"),
            event.replace("0.12", "0.4")
        );
    }
}
