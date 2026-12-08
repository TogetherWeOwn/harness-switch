//! Request handling: auth, the route table, and the fixed answers. No I/O except the wrapper's own
//! config and state files, and the user's UI file.

use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use harness_switch::clock::rfc3339;
use harness_switch::config;
use harness_switch::paths::Paths;
use serde_json::{Value, json};

use crate::api_call;
use crate::entries::{self, Generation};
use crate::http::{Request, Response};
use crate::routes::{self, Act, Ns, Refusal, Route, Writes};

const VERSION: &str = concat!("harness-switch-", env!("CARGO_PKG_VERSION"));
const COMMIT: &str = match option_env!("HARNESS_SWITCH_COMMIT") {
    Some(commit) => commit,
    None => "unknown",
};
const BUILD_DATE: &str = match option_env!("HARNESS_SWITCH_BUILD_DATE") {
    Some(date) => date,
    None => "unknown",
};
/// The upstream release whose management API this one mirrors. A constant: we never ask anyone for the latest.
const MIRRORED_UPSTREAM: &str = "v8.1.18";
const DEFAULT_PAGE_SIZE: usize = 50;
const EXPOSED_HEADERS: &str = "X-CPA-VERSION, X-CPA-COMMIT, X-CPA-BUILD-DATE, X-CPA-SUPPORT-PLUGIN, X-CPA-SERVER-ID, Location, Retry-After, ETag";
const ALLOWED_HEADERS: &str = "Authorization, Content-Type, X-Management-Key";
const READ_ONLY_METHODS: &str = "GET, HEAD, OPTIONS";

pub struct Api {
    pub paths: Paths,
    /// `None`: no key is configured, so every management route answers an empty 404, like upstream.
    pub key: Option<String>,
    pub ui_path: Option<PathBuf>,
    pub server_id: String,
    pub clock: fn() -> i64,
}

/// Compares in time that does not depend on where the first difference is.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

fn error(status: u16, message: &str) -> Response {
    Response::json(status, &json!({"error": message}))
}

fn refusal(refusal: &Refusal) -> Response {
    let mut body = json!({"error": refusal.error});
    if let Some(code) = refusal.code {
        body["code"] = json!(code);
    }
    Response::json(refusal.status, &body)
}

fn not_allowed() -> Response {
    Response::json(
        405,
        &json!({"error": "method not allowed: read-only API", "code": "read_only"}),
    )
    .with_header("Allow", READ_ONLY_METHODS)
}

fn bare_not_found() -> Response {
    Response::text(
        404,
        "text/plain; charset=utf-8",
        b"404 page not found".to_vec(),
    )
}

/// The path after `/v0/management` or `/v8/management`, with its namespace.
fn management_path(path: &str) -> Option<(Ns, &str)> {
    for (ns, prefix) in [(Ns::V0, "/v0/management"), (Ns::V8, "/v8/management")] {
        if let Some(sub) = path.strip_prefix(prefix)
            && (sub.is_empty() || sub.starts_with('/'))
        {
            return Some((ns, sub));
        }
    }
    None
}

fn is_model_path(path: &str) -> bool {
    ["/v1", "/v1beta"].iter().any(|root| {
        path.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

fn is_loopback(peer: Option<IpAddr>) -> bool {
    peer.is_some_and(|ip| ip.to_canonical().is_loopback())
}

fn etag(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"{hash:016x}\"")
}

impl Api {
    pub fn handle(&self, request: &Request) -> Response {
        let mut response = self.dispatch(request);
        let echoed = request.header("access-control-request-headers");
        let allowed = echoed.map_or_else(
            || ALLOWED_HEADERS.to_owned(),
            |echoed| format!("{ALLOWED_HEADERS}, {echoed}"),
        );
        response
            .headers
            .push(("Access-Control-Allow-Origin".to_owned(), "*".to_owned()));
        response.headers.push((
            "Access-Control-Allow-Methods".to_owned(),
            "GET, POST, PUT, PATCH, DELETE, OPTIONS".to_owned(),
        ));
        response
            .headers
            .push(("Access-Control-Allow-Headers".to_owned(), allowed));
        response.headers.push((
            "Access-Control-Expose-Headers".to_owned(),
            EXPOSED_HEADERS.to_owned(),
        ));
        response
    }

    fn dispatch(&self, request: &Request) -> Response {
        if request.method == "OPTIONS" {
            return Response::empty(204);
        }
        let path = request.path.as_str();
        let reads = matches!(request.method.as_str(), "GET" | "HEAD");
        match path {
            "/healthz" if reads => {
                return Response::json(200, &json!({"status": "ok"}));
            }
            "/management.html" if reads => return self.ui(),
            "/healthz" | "/management.html" => return not_allowed(),
            _ => {}
        }
        if is_model_path(path) {
            return Response::json(
                404,
                &json!({"error": "harness-switch does not proxy models", "code": "not_supported"}),
            );
        }
        let Some((ns, sub)) = management_path(path) else {
            return bare_not_found();
        };
        if self.key.is_none() {
            return Response::empty(404);
        }
        let Some(route) = routes::lookup(ns, sub) else {
            return bare_not_found();
        };
        let mut response = match self.authenticate(request) {
            Ok(()) => self
                .serve(ns, sub, route, request)
                .with_header("X-CPA-SERVER-ID", &self.server_id),
            Err(denied) => denied,
        };
        for (name, value) in [
            ("X-CPA-VERSION", VERSION),
            ("X-CPA-COMMIT", COMMIT),
            ("X-CPA-BUILD-DATE", BUILD_DATE),
            ("X-CPA-SUPPORT-PLUGIN", "0"),
        ] {
            response.headers.push((name.to_owned(), value.to_owned()));
        }
        response
    }

    /// Loopback peers only, then the key from `Authorization` (with or without `Bearer`) or `X-Management-Key`.
    /// There is no failed-attempt ban: on a loopback socket it only locks the owner out of their own tools.
    fn authenticate(&self, request: &Request) -> Result<(), Response> {
        if !is_loopback(request.peer) {
            return Err(error(403, "remote management disabled"));
        }
        let from_authorization = request
            .header("authorization")
            .map(str::trim)
            .map(|value| {
                value
                    .strip_prefix("Bearer ")
                    .or_else(|| value.strip_prefix("bearer "))
                    .unwrap_or(value)
                    .trim()
            })
            .filter(|value| !value.is_empty());
        let supplied = from_authorization.or_else(|| {
            request
                .header("x-management-key")
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });
        let Some(supplied) = supplied else {
            return Err(error(401, "missing management key"));
        };
        match &self.key {
            Some(key) if constant_time_eq(supplied, key) => Ok(()),
            _ => Err(error(401, "invalid management key")),
        }
    }

    fn serve(&self, ns: Ns, sub: &str, route: Route, request: &Request) -> Response {
        if matches!(request.method.as_str(), "GET" | "HEAD") {
            return match route.get {
                Some(act) => self.act(act, ns, sub, request),
                None => not_allowed(),
            };
        }
        match route.writes {
            Writes::NotAllowed => not_allowed(),
            Writes::Refuse(refused) => refusal(refused),
            Writes::UsageRead(refused) if request.method == "POST" => {
                self.usage_read(request, refused)
            }
            Writes::UsageRead(refused) => refusal(refused),
        }
    }

    /// `api-call`: answers a usage read from the recorded state. Nothing leaves this process, and the
    /// request's `header` is never read.
    fn usage_read(&self, request: &Request, refused: &Refusal) -> Response {
        let Some(index) = api_call::usage_read(&request.body) else {
            return refusal(refused);
        };
        let Ok((clis, _)) = config::load_file(&self.paths.config_file) else {
            return error(500, "cannot read the harness-switch config");
        };
        let Some((cli, usage)) = entries::usage_of(&self.paths, &clis, &index) else {
            return refusal(&routes::UNKNOWN_AUTH_INDEX);
        };
        match api_call::usage_body(cli, &usage, (self.clock)()) {
            Some(body) => Response::json(200, &api_call::reply(&body)),
            None => refusal(refused),
        }
    }

    fn act(&self, act: Act, ns: Ns, sub: &str, request: &Request) -> Response {
        let now = (self.clock)();
        match act {
            Act::Credentials => self.credentials(ns, request, now),
            Act::Models => {
                if request
                    .query("name")
                    .is_none_or(|name| name.trim().is_empty())
                {
                    return error(400, "name is required");
                }
                Response::json(200, &json!({"models": []}))
            }
            Act::EmptyObject => Response::json(200, &json!({})),
            Act::Queue => match request.query("count") {
                Some(count) if count.trim().parse::<usize>().is_ok_and(|n| n > 0) => {
                    Response::json(200, &json!([]))
                }
                Some(_) => error(400, "count must be a positive integer"),
                None => Response::json(200, &json!([])),
            },
            Act::StatsEnabled => Response::json(200, &json!({"usage-statistics-enabled": true})),
            Act::Config => self.config(ns),
            Act::Debug => Response::json(200, &json!({"debug": false})),
            Act::ServerId => Response::json(200, &json!({"server-id": self.server_id}))
                .with_header("Cache-Control", "no-store"),
            Act::LatestVersion => {
                Response::json(200, &json!({"latest-version": MIRRORED_UPSTREAM}))
            }
            Act::EmptyList(name) => Response::json(200, &json!({ name: [] })),
            Act::QuotaProviders => Response::json(200, &json!({"providers": []})),
            Act::LogsDisabled => error(400, "logging to file disabled"),
            Act::ErrorLogs => Response::json(200, &json!({"files": []})),
            Act::InFlight => Response::json(200, &json!({"in_flight": 0, "by_provider": {}})),
            Act::Plugins => Response::json(
                200,
                &json!({"plugins_enabled": false, "plugins_dir": "plugins", "plugins": []}),
            ),
            Act::ModelDefinitions => {
                let channel = sub.rsplit('/').next().unwrap_or_default().to_lowercase();
                Response::json(200, &json!({"channel": channel, "models": []}))
            }
            Act::RequestLogFlag => Response::json(200, &json!({"request-log": false})),
            Act::Refuse(refused) => refusal(refused),
        }
    }

    fn config(&self, ns: Ns) -> Response {
        match ns {
            Ns::V0 => Response::json(
                200,
                &json!({
                    "api-keys": [],
                    "debug": false,
                    "error-logs-max-files": 10,
                    "force-model-prefix": false,
                    "logging-to-file": false,
                    "logs-max-total-size-mb": 0,
                    "max-retry-credentials": 0,
                    "max-retry-interval": 0,
                    "proxy-url": "",
                    "quota-exceeded": {"switch-preview-model": false, "switch-project": false},
                    "redis-usage-queue-retention-seconds": 60,
                    "request-log": false,
                    "request-retry": 0,
                    "routing": {"strategy": "round-robin"},
                    "usage-statistics-enabled": true,
                    "ws-auth": false,
                }),
            ),
            Ns::V8 => {
                let response = Response::json(
                    200,
                    &json!({
                        "access": {"api-keys": []},
                        "api-keys": {},
                        "oauth": {"excluded-models": {}},
                        "observability": {
                            "logs": {
                                "debug": false,
                                "logging-to-file": false,
                                "logs-max-total-size-mb": 0,
                                "request-log": false,
                            },
                            "usage": {
                                "redis-usage-queue-retention-seconds": 60,
                                "usage-statistics-enabled": true,
                            },
                        },
                        "requests": {"proxy-url": ""},
                        "routing": {"retry": {"request-retry": 0}, "strategy": "round-robin"},
                        "server": {"server-id": self.server_id},
                    }),
                );
                let tag = etag(&response.body);
                response.with_header("ETag", &tag)
            }
        }
    }

    fn credentials(&self, ns: Ns, request: &Request, now: i64) -> Response {
        let page = match positive(request, "page") {
            Ok(page) => page,
            Err(response) => return response,
        };
        let page_size = match positive(request, "page_size") {
            Ok(size) => size,
            Err(response) => return response,
        };
        let Ok((clis, _)) = config::load_file(&self.paths.config_file) else {
            return error(500, "cannot read the harness-switch config");
        };
        let generation = match ns {
            Ns::V0 => Generation::V0,
            Ns::V8 => Generation::V8,
        };
        let name = request
            .query("name")
            .map(str::trim)
            .filter(|n| !n.is_empty());
        let index = request
            .query("auth_index")
            .map(str::trim)
            .filter(|n| !n.is_empty());
        let mut files = entries::all(&self.paths, &clis, now, generation);
        files.retain(|entry| {
            name.is_none_or(|name| entry["id"] == name || entry["name"] == name)
                && index.is_none_or(|index| entry["auth_index"] == index)
        });
        let total = files.len();
        let mut body = json!({"observed_at": rfc3339(now)});
        if page.is_some() || page_size.is_some() {
            let (page, size) = (page.unwrap_or(1), page_size.unwrap_or(DEFAULT_PAGE_SIZE));
            let start = (page - 1).saturating_mul(size).min(total);
            let end = start.saturating_add(size).min(total);
            files = files[start..end].to_vec();
            body["total"] = json!(total);
            body["page"] = json!(page);
            body["page_size"] = json!(size);
            body["has_more"] = json!(end < total);
        }
        body["files"] = Value::Array(files);
        Response::json(200, &body)
    }

    /// Served without a key, like upstream, from the file the user configured. Never downloaded.
    fn ui(&self) -> Response {
        let missing = || {
            Response::text(
                404,
                "text/plain; charset=utf-8",
                b"management.html is not installed; set ui_path in the [api] table".to_vec(),
            )
        };
        let Some(path) = self.ui_path.as_deref().map(ui_file) else {
            return missing();
        };
        match fs::read(&path) {
            Ok(bytes) => Response::text(200, "text/html; charset=utf-8", bytes),
            Err(_) => missing(),
        }
    }
}

/// A directory means the file `management.html` inside it, as upstream accepts either.
fn ui_file(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join("management.html")
    } else {
        path.to_owned()
    }
}

fn positive(request: &Request, name: &str) -> Result<Option<usize>, Response> {
    match request.query(name) {
        None => Ok(None),
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(value) if value > 0 => Ok(Some(value)),
            _ => Err(error(400, &format!("{name} must be a positive integer"))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_compare_by_content_not_prefix() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
        assert!(!constant_time_eq("", "a"));
    }

    #[test]
    fn only_loopback_peers_count_as_local() {
        let ip = |text: &str| text.parse::<IpAddr>().ok();
        assert!(is_loopback(ip("127.0.0.1")));
        assert!(is_loopback(ip("::1")));
        assert!(is_loopback(ip("::ffff:127.0.0.1")));
        assert!(!is_loopback(ip("192.0.2.1")));
        assert!(!is_loopback(ip("::ffff:192.0.2.1")));
        assert!(!is_loopback(None));
    }

    #[test]
    fn management_paths_need_a_segment_boundary() {
        assert_eq!(
            management_path("/v0/management/config"),
            Some((Ns::V0, "/config"))
        );
        assert_eq!(management_path("/v8/management"), Some((Ns::V8, "")));
        assert_eq!(management_path("/v0/managementx"), None);
        assert_eq!(management_path("/v1/management"), None);
    }
}
