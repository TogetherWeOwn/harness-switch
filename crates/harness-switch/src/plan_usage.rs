//! The answer to Claude Code's `get_usage`. It names no account, and Claude Code can answer with what it cached in the
//! config folder, which every account shares. So the answer is no reading: nothing of it is recorded, and the host gets
//! the pool of the recorded readings in its place, in the shape of the answer.

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::clock;
use crate::rank;
use crate::rewrite::{LazyView, Line, entries};
use crate::usage::Window;

/// The windows that the answer lists by name and that limit Claude Code. Others, such as `seven_day_cowork`, do not.
const NAMED: [&str; 4] = [
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
];

/// From what percent on a row of `limits` is a warning or critical.
#[derive(Clone, Copy, Deserialize)]
struct Meter {
    warning: f64,
    critical: f64,
}

impl Default for Meter {
    /// Those of the answer in `tests/fixtures`, for an answer that has none.
    fn default() -> Self {
        Self {
            warning: 75.0,
            critical: 90.0,
        }
    }
}

/// A window of the pool, as the answer writes one.
struct Shown<'a> {
    name: &'a str,
    percent: i64,
    precise: f64,
    resets_at: String,
}

impl<'a> Shown<'a> {
    /// `percent` is rounded from the share that an event shows, so a tool that rounds the event gets the same number.
    fn new(name: &'a str, pooled: Window) -> Self {
        let precise = (pooled.used * 10_000.0).round() / 10_000.0 * 100.0;
        Self {
            name,
            percent: precise.round() as i64,
            precise: (precise * 100.0).round() / 100.0,
            resets_at: clock::rfc3339(pooled.resets_at).replace('Z', "+00:00"),
        }
    }

    /// The model whose own week this is, as the answer writes its name.
    fn model(&self) -> Option<String> {
        let (first, rest) = rank::family(self.name)?.split_at(1);
        Some(first.to_ascii_uppercase() + rest)
    }

    fn named(&self) -> Value {
        json!({
            "utilization": self.percent,
            "utilization_precise": self.precise,
            "resets_at": self.resets_at,
            "limit_dollars": null,
            "used_dollars": null,
            "remaining_dollars": null,
            "locked_reason": null,
        })
    }

    /// Its row in `model_scoped`, which has only the models without a name of their own in the answer.
    fn model_scoped(&self) -> Option<Value> {
        let model = self.model().filter(|_| !NAMED.contains(&self.name))?;
        Some(json!({
            "display_name": model,
            "utilization": self.percent,
            "utilization_precise": self.precise,
            "resets_at": self.resets_at,
        }))
    }

    /// Its row in `limits`.
    fn limit(&self, meter: Meter) -> Value {
        let (kind, group) = match self.name {
            "five_hour" => ("session", "session"),
            "seven_day" => ("weekly_all", "weekly"),
            _ => ("weekly_scoped", "weekly"),
        };
        let percent = self.percent as f64;
        let severity = if percent >= meter.critical {
            "critical"
        } else if percent >= meter.warning {
            "warning"
        } else {
            "normal"
        };
        let scope = self.model().map(
            |model| json!({ "model": { "display_name": model, "id": null }, "surface": null }),
        );
        let mut row = json!({
            "kind": kind,
            "group": group,
            "percent": self.percent,
            "percent_precise": self.precise,
            "resets_at": self.resets_at,
            "severity": severity,
            "is_active": false,
            "scope": scope,
        });
        if let Some(family) = rank::family(self.name) {
            row["scope_key"] = family.into();
        }
        row
    }
}

/// Puts the pool in the `body` of an answer to `get_usage`. A `body` that answers another request stays as it is.
pub fn pool(line: &mut Line, body: &RawValue, view: &LazyView) {
    let mut parts = entries(body);
    let (Some(available), Some(limits)) = (
        parts.remove("rate_limits_available"),
        parts.remove("rate_limits"),
    ) else {
        return;
    };
    let view = view();
    let windows: Vec<_> = view
        .pool
        .windows
        .iter()
        .filter(|(name, _)| NAMED.contains(&name.as_str()) || rank::family(name).is_some())
        .map(|(name, &window)| Shown::new(name, window))
        .collect();
    let unknown = limits.get() == "null";
    if unknown && windows.is_empty() || !unknown && view.alone {
        return;
    }
    line.replace(limits, rate_limits(limits, &windows).to_string());
    if !windows.is_empty() && available.get() != "true" {
        line.replace(available, "true".to_owned());
    }
}

/// `answered` with the `windows` in every place that repeats one. All the rest of it can be another account's usage, so it
/// becomes `null`, as a window that is not there does in Claude Code's own answer. Only the thresholds of the `meter` stay.
fn rate_limits(answered: &RawValue, windows: &[Shown]) -> Value {
    let answered = entries(answered);
    let parsed = |raw: &RawValue| serde_json::from_str(raw.get()).unwrap_or_default();
    let mut shown: Map<String, Value> = answered
        .iter()
        .map(|(key, &raw)| match key.as_str() {
            "meter" => (key.clone(), parsed(raw)),
            _ => (key.clone(), Value::Null),
        })
        .collect();
    let meter = answered.get("meter");
    let meter = meter
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or_default();
    for name in NAMED {
        let window = windows.iter().find(|window| window.name == name);
        shown.insert(name.to_owned(), window.map(Shown::named).into());
    }
    let limits: Vec<_> = windows.iter().map(|window| window.limit(meter)).collect();
    let models: Vec<_> = windows.iter().filter_map(Shown::model_scoped).collect();
    shown.insert("limits".to_owned(), limits.into());
    shown.insert("model_scoped".to_owned(), models.into());
    shown.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude;
    use crate::rewrite::View;
    use crate::usage::{Pool, Usage};

    const ANSWER: &str = include_str!("../tests/fixtures/usage_response.json");
    const FAR: i64 = 4_102_444_800;

    fn at(used: f64, resets_at: i64) -> Window {
        Window::new(used, resets_at)
    }

    /// What the host gets of `answer`.
    fn shown(answer: &str, pool: &[(&str, Window)], alone: bool) -> String {
        let view = || View {
            pool: Pool {
                windows: pool.iter().map(|(n, w)| ((*n).to_owned(), *w)).collect(),
                all_out_until: None,
            },
            own: Usage::default(),
            alone,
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
    fn the_pool_has_the_shape_of_the_answer_and_nothing_of_its_usage() {
        let pool = [
            ("seven_day", at(0.803, FAR)),
            ("seven_day_fable", at(0.12, FAR)),
        ];
        // The fixture's own numbers, so only what the pool cannot say differs.
        let mut expected = usage_in(&ANSWER.replace("81", "80"));
        for of_one_account in [
            "extra_usage",
            "spend",
            "seven_day_breakdown",
            "weekly_scoped_shares",
        ] {
            expected[of_one_account] = Value::Null;
        }
        expected["limits"][0]["is_active"] = false.into();
        // The answer writes a precise 12 without a decimal point.
        let numbers = |value: &Value| value.to_string().replace("12.0", "12");
        assert_eq!(
            numbers(&usage_in(&shown(ANSWER, &pool, false))),
            numbers(&expected)
        );
    }

    #[test]
    fn every_window_of_the_pool_is_in_every_place_that_can_show_it() {
        let pool = [
            ("five_hour", at(0.6, FAR)),
            ("seven_day", at(0.916_66, FAR - 60)),
            ("seven_day_cowork", at(1.0, FAR)),
            ("seven_day_fable", at(0.755, FAR)),
            ("seven_day_opus", at(0.4, FAR)),
        ];
        let usage = usage_in(&shown(ANSWER, &pool, false));
        let rows = |list: &str, key: &str| -> Vec<Value> {
            let rows = usage[list].as_array().expect("rows").iter();
            rows.map(|row| row[key].clone()).collect()
        };
        assert_eq!(usage["seven_day"]["utilization"], 92);
        assert_eq!(usage["seven_day"]["utilization_precise"], 91.67);
        assert_eq!(usage["seven_day"]["resets_at"], "2099-12-31T23:59:00+00:00");
        assert_eq!(usage["seven_day_opus"]["utilization"], 40);
        assert_eq!(usage["seven_day_cowork"], Value::Null);
        assert_eq!(rows("limits", "percent"), [60, 92, 76, 40]);
        assert_eq!(
            rows("limits", "severity"),
            ["normal", "critical", "warning", "normal"]
        );
        assert_eq!(rows("model_scoped", "display_name"), ["Fable"]);
        assert_eq!(rows("model_scoped", "utilization"), [76]);
    }

    #[test]
    fn an_answer_shows_no_number_that_no_account_has_a_reading_for() {
        let usage = usage_in(&shown(ANSWER, &[], false));
        for (key, value) in usage.as_object().expect("an object") {
            match key.as_str() {
                "limits" | "model_scoped" => assert_eq!(*value, json!([]), "{key}"),
                "meter" => assert_eq!(value["critical"], 90),
                _ => assert_eq!(*value, Value::Null, "{key}"),
            }
        }
    }

    #[test]
    fn a_lone_account_on_the_callers_own_config_keeps_the_clis_answer() {
        let pool = [("seven_day", at(0.5, FAR))];
        assert_eq!(shown(ANSWER, &pool, true), ANSWER);
        let start = ANSWER.find(r#"{"five_hour""#).expect("limits");
        let end = ANSWER.find(r#","behaviors""#).expect("the end");
        let unknown = ANSWER.replace(&ANSWER[start..end], "null");
        assert_eq!(
            usage_in(&shown(&unknown, &pool, true))["seven_day"]["utilization"],
            50
        );
        assert_eq!(shown(&unknown, &[], true), unknown);
    }

    #[test]
    fn an_answer_to_another_request_stays_as_it_is() {
        let pool = [("seven_day", at(0.5, FAR))];
        for body in [
            r#"{"subtype":"success","request_id":"u1","response":{"rate_limits":{"seven_day":{"utilization":1}}}}"#,
            r#"{"subtype":"success","request_id":"u1","response":{"commands":[]}}"#,
            r#"{"subtype":"error","request_id":"u1","error":"rate_limits_available rate_limits"}"#,
        ] {
            let answer = format!(r#"{{"type":"control_response","response":{body}}}"#);
            assert_eq!(shown(&answer, &pool, false), answer);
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
        let pool = [("seven_day_fable", at(0.4, FAR))];
        assert_eq!(shown(&event, &pool, false), event.replace("0.12", "0.4"));
    }
}
