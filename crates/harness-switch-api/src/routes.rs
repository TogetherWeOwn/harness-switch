//! The route table: every management route upstream CLIProxyAPI v8.1.18 has, and what harness-switch
//! answers for it. S = serve recorded data, T = fixed stub, R = refuse. See the "Usage API" README section.
//!
//! A known path with a method the table does not serve answers 405 (or the row's own refusal), never a
//! bare 404, so a client that falls back from v8 to v0 on a plain 404 never mistakes a refusal for absence.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ns {
    V0,
    V8,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub error: &'static str,
    pub code: Option<&'static str>,
}

const fn refuse(status: u16, error: &'static str) -> Refusal {
    Refusal {
        status,
        error,
        code: Some("read_only"),
    }
}

/// What `api-call` answers for anything that is not a usage read it can serve from recorded state.
pub static API_CALL: Refusal = refuse(
    403,
    "harness-switch is read-only and never proxies or exports credentials",
);
pub static UNKNOWN_AUTH_INDEX: Refusal = Refusal {
    status: 404,
    error: "auth credential not found for auth_index",
    code: None,
};
pub static DOWNLOAD: Refusal = refuse(403, "credential download is disabled");
pub static SIGN_IN: Refusal = refuse(
    403,
    "credential sign-in, refresh and verification are disabled",
);
pub static RESET: Refusal = refuse(
    403,
    "harness-switch is read-only; cooldowns cannot be reset",
);
pub static STATS_WRITE: Refusal = refuse(
    403,
    "harness-switch is read-only; usage statistics cannot be switched",
);
pub static STORE: Refusal = refuse(403, "the plugin store is disabled");
pub static MODELS_REFRESH: Refusal = refuse(403, "model definitions are not refreshed");
pub static CONFIG_YAML: Refusal = Refusal {
    status: 404,
    error: "config.yaml is not served",
    code: Some("not_supported"),
};
pub static NOT_SERVED: Refusal = Refusal {
    status: 404,
    error: "not served by harness-switch",
    code: Some("not_supported"),
};
pub static QUOTA_FETCH: Refusal = Refusal {
    status: 501,
    error: "no quota provider available for credential",
    code: None,
};
pub static PLUGIN_QUOTA: Refusal = Refusal {
    status: 404,
    error: "quota provider not found for plugin",
    code: None,
};
pub static NO_LOG: Refusal = Refusal {
    status: 404,
    error: "log not found",
    code: None,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// S: the account list.
    Credentials,
    /// T: `{"models": []}`; `name` is required.
    Models,
    /// T: `{}`.
    EmptyObject,
    /// T: `[]`; `count` must be a positive integer.
    Queue,
    /// S: always `true`.
    StatsEnabled,
    /// S: a minimal config tree with no secrets.
    Config,
    Debug,
    ServerId,
    LatestVersion,
    /// T: `{"<name>": []}`.
    EmptyList(&'static str),
    QuotaProviders,
    LogsDisabled,
    ErrorLogs,
    InFlight,
    Plugins,
    ModelDefinitions,
    RequestLogFlag,
    Refuse(&'static Refusal),
}

#[derive(Clone, Copy, Debug)]
pub enum Writes {
    /// Anything but GET/HEAD answers 405 with an `Allow` header.
    NotAllowed,
    Refuse(&'static Refusal),
    /// S: `POST` is a usage read answered from recorded state; every other write is refused.
    UsageRead(&'static Refusal),
}

#[derive(Clone, Copy, Debug)]
pub struct Route {
    /// `None`: the path has no read handler, so every method is a write.
    pub get: Option<Act>,
    pub writes: Writes,
}

const fn read(get: Act) -> Route {
    Route {
        get: Some(get),
        writes: Writes::NotAllowed,
    }
}

const fn write_only() -> Route {
    Route {
        get: None,
        writes: Writes::NotAllowed,
    }
}

const fn refused(refusal: &'static Refusal) -> Route {
    Route {
        get: Some(Act::Refuse(refusal)),
        writes: Writes::Refuse(refusal),
    }
}

/// `(v0 path, v8 path, route)`. An empty path means the route does not exist in that namespace.
/// A `:name` segment matches any one segment.
static TABLE: &[(&str, &str, Route)] = &[
    // Accounts and passive quota.
    ("/auth-files", "/credentials", read(Act::Credentials)),
    (
        "/auth-files/models",
        "/credentials/models",
        read(Act::Models),
    ),
    (
        "/auth-files/download",
        "/credentials/download",
        refused(&DOWNLOAD),
    ),
    ("/auth-files/status", "/credentials/status", write_only()),
    ("/auth-files/fields", "/credentials/fields", write_only()),
    (
        "/auth-files/refresh",
        "/credentials/refresh",
        refused(&SIGN_IN),
    ),
    ("", "/credentials/verify", refused(&SIGN_IN)),
    ("/vertex/import", "", refused(&SIGN_IN)),
    ("/oauth-callback", "/oauth/callback", refused(&SIGN_IN)),
    ("/oauth-session", "/oauth/session", refused(&SIGN_IN)),
    ("/get-auth-status", "/oauth/status", refused(&SIGN_IN)),
    ("", "/oauth/import", refused(&SIGN_IN)),
    ("", "/oauth/auth-url", refused(&SIGN_IN)),
    ("", "/oauth/siwc/bind", refused(&SIGN_IN)),
    ("", "/oauth/siwc/status", refused(&SIGN_IN)),
    ("", "/credentials/siwc/status", refused(&SIGN_IN)),
    ("/anthropic-auth-url", "", refused(&SIGN_IN)),
    ("/codex-auth-url", "", refused(&SIGN_IN)),
    ("/antigravity-auth-url", "", refused(&SIGN_IN)),
    ("/kimi-auth-url", "", refused(&SIGN_IN)),
    ("/kimi-ai-auth-url", "", refused(&SIGN_IN)),
    ("/xai-auth-url", "", refused(&SIGN_IN)),
    ("/devin-auth-url", "", refused(&SIGN_IN)),
    ("/meta-auth-url", "", refused(&SIGN_IN)),
    // Usage and the request path.
    (
        "/api-key-usage",
        "/observability/usage/api-keys",
        read(Act::EmptyObject),
    ),
    (
        "/usage-queue",
        "/observability/usage/queue",
        read(Act::Queue),
    ),
    (
        "/usage-statistics-enabled",
        "/config/observability/usage/usage-statistics-enabled",
        Route {
            get: Some(Act::StatsEnabled),
            writes: Writes::Refuse(&STATS_WRITE),
        },
    ),
    (
        "/api-call",
        "/requests/api-call",
        Route {
            get: Some(Act::Refuse(&API_CALL)),
            writes: Writes::UsageRead(&API_CALL),
        },
    ),
    ("/quota/fetch", "", refused(&QUOTA_FETCH)),
    ("/quota/providers", "", read(Act::QuotaProviders)),
    ("/quota/reset", "", refused(&RESET)),
    ("/reset-quota", "", refused(&RESET)),
    ("", "/routing/cooldown/reset", refused(&RESET)),
    ("", "/routing/session-affinity", write_only()),
    // Config and server identity.
    ("/config", "/config", read(Act::Config)),
    ("/config.yaml", "/config.yaml", refused(&CONFIG_YAML)),
    ("/debug", "", read(Act::Debug)),
    ("", "/server/server-id", read(Act::ServerId)),
    (
        "/latest-version",
        "/server/latest-version",
        read(Act::LatestVersion),
    ),
    (
        "/api-keys",
        "/config/access/api-keys",
        read(Act::EmptyList("api-keys")),
    ),
    // Logs.
    ("/logs", "/observability/logs", read(Act::LogsDisabled)),
    (
        "/request-error-logs",
        "/observability/logs/errors",
        read(Act::ErrorLogs),
    ),
    (
        "/request-error-logs/:name",
        "/observability/logs/errors/:name",
        refused(&NO_LOG),
    ),
    (
        "/request-log-by-id/:id",
        "/observability/logs/requests/:id",
        refused(&NO_LOG),
    ),
    ("/request-log", "", read(Act::RequestLogFlag)),
    ("", "/observability/requests/in-flight", read(Act::InFlight)),
    // Plugins and model registry.
    ("/plugins", "/plugins", read(Act::Plugins)),
    ("/plugin-store", "/plugins/store", refused(&STORE)),
    (
        "/plugin-store/:id/install",
        "/plugins/store/:id/install",
        refused(&STORE),
    ),
    ("/plugins/:id", "/plugins/:id", write_only()),
    ("/plugins/:id/enabled", "", write_only()),
    ("/plugins/:id/config", "", write_only()),
    (
        "/plugins/:id/quota",
        "/plugins/:id/quota",
        refused(&PLUGIN_QUOTA),
    ),
    ("/plugins/:id/quota/reset", "", refused(&RESET)),
    (
        "/model-definitions/:channel",
        "/routing/model-definitions/:channel",
        read(Act::ModelDefinitions),
    ),
    (
        "",
        "/routing/model-definitions/refresh",
        refused(&MODELS_REFRESH),
    ),
    ("", "/models/refresh", refused(&MODELS_REFRESH)),
];

/// v0 list-valued config routes whose upstream body is `{"<name>": [...]}`. Upstream fills them with real keys.
const V0_KEY_LISTS: &[&str] = &[
    "gemini-api-key",
    "interactions-api-key",
    "claude-api-key",
    "codex-api-key",
    "xai-api-key",
    "meta-api-key",
    "openai-compatibility",
    "vertex-api-key",
];

/// v0 config getters we do not mirror. Reading them is answered, never a bare 404; writing them is 405.
const V0_SETTINGS: &[&str] = &[
    "logging-to-file",
    "logs-max-total-size-mb",
    "error-logs-max-files",
    "proxy-url",
    "quota-exceeded/switch-project",
    "quota-exceeded/switch-preview-model",
    "ws-auth",
    "request-retry",
    "max-retry-credentials",
    "max-retry-interval",
    "force-model-prefix",
    "routing/strategy",
    "oauth-excluded-models",
    "oauth-model-alias",
    "oauth-request-scoped-errors",
];

fn matches(pattern: &str, path: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let mut want = pattern.split('/');
    let mut have = path.split('/');
    loop {
        match (want.next(), have.next()) {
            (None, None) => return true,
            (Some(w), Some(h)) if w.starts_with(':') => {
                if h.is_empty() {
                    return false;
                }
            }
            (Some(w), Some(h)) if w == h => {}
            _ => return false,
        }
    }
}

fn pattern(entry: &(&'static str, &'static str, Route), ns: Ns) -> &'static str {
    match ns {
        Ns::V0 => entry.0,
        Ns::V8 => entry.1,
    }
}

/// `sub` is the path after `/v0/management` or `/v8/management`. `None` means upstream has no such route.
pub fn lookup(ns: Ns, sub: &str) -> Option<Route> {
    // A literal pattern wins over a `:param` one: `/plugins/store` is the store, not a plugin named `store`.
    let hit = |literal: bool| {
        TABLE.iter().find(|entry| {
            let pattern = pattern(entry, ns);
            matches(pattern, sub) && !pattern.contains(':') == literal
        })
    };
    if let Some(entry) = hit(true).or_else(|| hit(false)) {
        return Some(entry.2);
    }
    let not_served = read(Act::Refuse(&NOT_SERVED));
    match ns {
        Ns::V0 => {
            let name = sub.strip_prefix('/')?;
            if let Some(list) = V0_KEY_LISTS.iter().find(|list| **list == name) {
                return Some(read(Act::EmptyList(list)));
            }
            V0_SETTINGS.contains(&name).then_some(not_served)
        }
        // The v8 config tree mirrors the YAML; everything under it that is not listed above is not served.
        Ns::V8 => sub.starts_with("/config/").then_some(not_served),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn param_segments_match_one_non_empty_segment() {
        assert!(matches("/plugins/:id/quota", "/plugins/x/quota"));
        assert!(!matches("/plugins/:id/quota", "/plugins//quota"));
        assert!(!matches("/plugins/:id", "/plugins/x/quota"));
        assert!(!matches("", "/anything"));
    }

    #[test]
    fn a_literal_path_beats_a_param_path() {
        let store = lookup(Ns::V8, "/plugins/store").expect("route");
        assert!(matches!(store.get, Some(Act::Refuse(refusal)) if refusal == &STORE));
        let plugin = lookup(Ns::V8, "/plugins/example").expect("route");
        assert!(plugin.get.is_none());
    }

    #[test]
    fn the_namespaces_differ_like_upstream() {
        assert!(lookup(Ns::V0, "/credentials").is_none());
        assert!(lookup(Ns::V8, "/auth-files").is_none());
        assert!(lookup(Ns::V0, "/usage").is_none());
        assert!(lookup(Ns::V8, "/server/server-id").is_some());
        assert!(lookup(Ns::V0, "/server/server-id").is_none());
    }
}
