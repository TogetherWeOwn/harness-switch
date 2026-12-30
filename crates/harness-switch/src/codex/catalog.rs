use serde::Deserialize;
use serde_json::Value;

use crate::config::{Account, CliSetup};
use crate::store::Store;
use crate::usage::{Quota, Usage};
use crate::{clock, launch, rank};

fn effort_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value["reasoningEffort"].as_str())
        .or_else(|| value["effort"].as_str())
}

pub fn supports(usage: &Usage, model: &str, effort: Option<&str>) -> Option<bool> {
    let has = usage.models.include(model)?;
    if !has {
        return Some(false);
    }
    let Some(effort) = effort else {
        return Some(true);
    };
    let row = usage
        .models
        .codex_rows
        .iter()
        .find(|row| row["model"] == model)?;
    let levels = row["supportedReasoningEfforts"].as_array()?;
    Some(levels.iter().any(|entry| effort_id(entry) == Some(effort)))
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Query {
    include_hidden: Option<bool>,
    model_provider: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
}

impl Query {
    pub fn merge(
        &self,
        line: &[u8],
        setup: &CliSetup,
        store: &Store,
        own: &Account,
    ) -> Option<Vec<u8>> {
        if self.model_provider.is_some() || self.cursor.is_some() {
            return None;
        }
        let mut reply: Value = serde_json::from_slice(line).ok()?;
        if !reply["result"]["nextCursor"].is_null() {
            return None;
        }
        let rows = reply["result"]["data"].as_array_mut()?;
        let usages = store.load_all(&setup.accounts, Quota::Main);
        let now = clock::now();
        for candidate in launch::candidates(setup, &usages, &Default::default()) {
            if candidate.id == &own.id || !rank::may_have(&candidate, None, now) {
                continue;
            }
            for row in &candidate.usage.models.codex_rows {
                if self.include_hidden != Some(true) && row["hidden"] == true {
                    continue;
                }
                let Some(id) = row["id"].as_str() else {
                    continue;
                };
                if let Some(existing) = rows.iter_mut().find(|r| r["id"] == id) {
                    merge_efforts(existing, row);
                } else {
                    let mut extra = row.clone();
                    extra["isDefault"] = false.into();
                    rows.push(extra);
                }
            }
        }
        if self.limit.is_some_and(|limit| rows.len() > limit) {
            return None;
        }
        let mut bytes = serde_json::to_vec(&reply).ok()?;
        bytes.push(b'\n');
        Some(bytes)
    }
}

fn merge_efforts(target: &mut Value, row: &Value) {
    let Some(levels) = row["supportedReasoningEfforts"].as_array() else {
        return;
    };
    if target["supportedReasoningEfforts"].is_null() {
        target["supportedReasoningEfforts"] = Value::Array(Vec::new());
    }
    let Some(out) = target["supportedReasoningEfforts"].as_array_mut() else {
        return;
    };
    for level in levels {
        if let Some(id) = effort_id(level)
            && !out.iter().any(|v| effort_id(v) == Some(id))
        {
            out.push(level.clone());
        }
    }
}
