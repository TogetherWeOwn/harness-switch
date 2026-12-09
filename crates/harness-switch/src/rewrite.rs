//! Fills a CLI's own JSON line with the pool's usage numbers and reset times, so the host sees every account
//! together in the exact shape the CLI printed. Only the bytes of a value that changes are replaced.

use std::collections::BTreeMap;
use std::ops::Range;

use serde_json::value::RawValue;

use crate::usage::{Pool, Usage};

/// What a rewrite may show: the pool across the CLI's accounts and the usage of the account the line came from.
pub struct View {
    pub pool: Pool,
    pub own: Usage,
    pub now: i64,
}

/// Builds the view only when a line needs it, so lines without usage cost nothing.
pub type LazyView<'a> = dyn Fn() -> View + 'a;

/// One JSON line and the value replacements collected for it.
pub struct Line<'a> {
    text: &'a str,
    pub root: &'a RawValue,
    edits: Vec<(Range<usize>, String)>,
}

impl<'a> Line<'a> {
    pub fn new(bytes: &'a [u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        Some(Self {
            text,
            root: serde_json::from_str(text).ok()?,
            edits: Vec::new(),
        })
    }

    fn span(&self, part: &str) -> Range<usize> {
        let start = part.as_ptr() as usize - self.text.as_ptr() as usize;
        start..start + part.len()
    }

    /// Sets a number, keeping an integer an integer, unless it already holds that value.
    pub fn set_number(&mut self, raw: Option<&RawValue>, value: f64) {
        let Some(token) = raw.map(RawValue::get) else {
            return;
        };
        let Ok(old) = token.parse::<f64>() else {
            return;
        };
        let integer = !token.contains(['.', 'e', 'E']);
        let new = if integer {
            value.round()
        } else {
            (value * 10_000.0).round() / 10_000.0
        };
        if new != old {
            let text = if integer {
                format!("{}", new as i64)
            } else {
                new.to_string()
            };
            self.edits.push((self.span(token), text));
        }
    }

    /// Replaces the string value `raw` with `value` unless `same` says it already means the same.
    pub fn set_string(&mut self, raw: Option<&RawValue>, value: &str, same: impl Fn(&str) -> bool) {
        let Some(raw) = raw else {
            return;
        };
        if string(raw).is_some_and(|old| !same(&old))
            && let Ok(quoted) = serde_json::to_string(value)
        {
            self.edits.push((self.span(raw.get()), quoted));
        }
    }

    /// Replaces the first `old` inside the string value `raw` with `new`, leaving the rest of the string as written.
    pub fn replace_within(&mut self, raw: &RawValue, old: &str, new: &str) {
        let token = raw.get();
        if old != new
            && let Some(at) = token.find(old)
        {
            let start = self.span(token).start + at;
            self.edits.push((start..start + old.len(), new.to_owned()));
        }
    }

    /// The rewritten line, or `None` when nothing changed.
    pub fn finish(mut self) -> Option<Vec<u8>> {
        if self.edits.is_empty() {
            return None;
        }
        self.edits
            .sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
        let mut text = self.text.to_owned();
        for (range, value) in self.edits {
            text.replace_range(range, &value);
        }
        Some(text.into_bytes())
    }
}

/// The members of a JSON object, each still pointing into the line.
pub fn entries(raw: &RawValue) -> BTreeMap<String, &RawValue> {
    serde_json::from_str(raw.get()).unwrap_or_default()
}

pub fn field<'a>(raw: &'a RawValue, key: &str) -> Option<&'a RawValue> {
    entries(raw).remove(key)
}

/// The elements of a JSON array, each still pointing into the line.
pub fn items(raw: &RawValue) -> Vec<&RawValue> {
    serde_json::from_str(raw.get()).unwrap_or_default()
}

pub fn string(raw: &RawValue) -> Option<String> {
    serde_json::from_str(raw.get()).ok()
}

pub fn string_field(raw: &RawValue, key: &str) -> Option<String> {
    field(raw, key).and_then(string)
}

pub fn number_field(raw: &RawValue, key: &str) -> Option<i64> {
    field(raw, key).and_then(|value| serde_json::from_str(value.get()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_changed_values_change_and_every_other_byte_stays() {
        let input = br#"{"b": {"n":42,"f":0.5,"s":"a\u00b7b at 3pm"} ,"a":[1, {"t":"2100-01-01T00:00:00Z"}]}"#;
        let mut line = Line::new(input).expect("json");
        let b = field(line.root, "b").expect("b");
        line.set_number(field(b, "n"), 26.4);
        line.set_number(field(b, "f"), 0.123_456);
        line.replace_within(field(b, "s").expect("s"), "3pm", "4pm");
        let t = field(items(field(line.root, "a").expect("a"))[1], "t");
        line.set_string(t, "2099-12-31T19:00:00Z", |old| old == "x");
        assert_eq!(
            String::from_utf8(line.finish().expect("changed")).expect("utf-8"),
            r#"{"b": {"n":26,"f":0.1235,"s":"a\u00b7b at 4pm"} ,"a":[1, {"t":"2099-12-31T19:00:00Z"}]}"#
        );
    }

    #[test]
    fn a_value_that_already_matches_leaves_the_line_alone() {
        let mut line = Line::new(br#"{"n":42,"f":0.79,"z":null}"#).expect("json");
        line.set_number(field(line.root, "n"), 42.000_000_000_000_01);
        line.set_number(field(line.root, "f"), 0.79);
        line.set_number(field(line.root, "z"), 1.0);
        line.set_number(field(line.root, "missing"), 1.0);
        assert_eq!(line.finish(), None);
        assert!(Line::new(b"not json").is_none());
    }
}
