//! Contract tests. The goldens in `tests/goldens` are derived from the CLIProxyAPI v8.1.18 sources (none was
//! recorded from a running server). Every route in the support/stub/refuse table is called over a real loopback
//! socket and compared with its golden. Only what the contract marks dynamic is normalized: `auth_index`
//! (ours is a hash of our own account id) and the version, commit, build-date and ETag header values.
//! Fields we leave out on purpose are listed in `OMITTED_FIELDS` and `OMITTED_SIGNALS`.
mod support;

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use harness_switch::store::Store;
use harness_switch::usage::{AccountId, UsageUpdate, Window};
use harness_switch_api::entries::auth_index;
use harness_switch_api::server;
use serde_json::{Map, Value, json};
use support::{KEY, Reply, SERVER_ID, UI_HTML, World, authed, call, in_process};

const OMITTED_FIELDS: &[&str] = &["email", "account", "project_id", "id_token"];
const OMITTED_SIGNALS: &[&str] = &[
    "Anthropic-Ratelimit-Unified-5h-Status",
    "Anthropic-Ratelimit-Unified-7d-Status",
    "Anthropic-Ratelimit-Unified-Representative-Claim",
    "Anthropic-Ratelimit-Unified-Reset",
    "Anthropic-Ratelimit-Unified-Status",
];

fn golden(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/goldens")
        .join(format!("{name}.json"));
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).expect("golden is JSON")
}

fn running(world: &World) -> (server::Running, SocketAddr) {
    let running =
        server::start(world.api(Some(KEY)), "127.0.0.1:0".parse().expect("addr")).expect("start");
    let addr = running.addr();
    (running, addr)
}

fn send(addr: SocketAddr, golden: &Value) -> Reply {
    let request = &golden["request"];
    let headers: Vec<(&str, &str)> = request["headers"]
        .as_object()
        .expect("request headers")
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str().expect("header value")))
        .collect();
    call(
        addr,
        request["method"].as_str().expect("method"),
        request["path"].as_str().expect("path"),
        &headers,
        "",
    )
}

fn check_headers(name: &str, golden: &Value, reply: &Reply) {
    let expected = golden["response"]["headers"].as_object().expect("headers");
    for (header, want) in expected {
        let want = want.as_str().expect("header value");
        let got = reply
            .header(header)
            .unwrap_or_else(|| panic!("{name}: missing header {header}"));
        match header.as_str() {
            "Access-Control-Expose-Headers" => {
                let listed = want.split(", ...").next().expect("list");
                assert!(got.starts_with(listed), "{name}: {header}: {got}");
            }
            "X-CPA-VERSION" => assert!(got.starts_with("harness-switch-"), "{name}: {got}"),
            "X-CPA-COMMIT" | "X-CPA-BUILD-DATE" => assert!(!got.is_empty(), "{name}: {header}"),
            "ETag" => assert!(got.starts_with('"') && got.ends_with('"'), "{name}: {got}"),
            _ => assert_eq!(got, want, "{name}: {header}"),
        }
    }
    for header in [
        "X-CPA-SERVER-ID",
        "X-CPA-VERSION",
        "Allow",
        "ETag",
        "Cache-Control",
    ] {
        if !expected.contains_key(header) {
            assert_eq!(reply.header(header), None, "{name}: unexpected {header}");
        }
    }
}

fn normalize(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(index) = map.get_mut("auth_index") {
                let text = index.as_str().expect("auth_index is a string");
                assert!(
                    text.len() == 16 && text.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
                    "auth_index: {text}"
                );
                *index = json!("<index>");
            }
            map.values_mut().for_each(normalize);
        }
        Value::Array(items) => items.iter_mut().for_each(normalize),
        _ => {}
    }
}

fn without_omitted(mut entry: Value) -> Value {
    let map = entry.as_object_mut().expect("entry");
    for field in OMITTED_FIELDS {
        map.remove(*field);
    }
    if let Some(signals) = map["quota"]["signals"].as_object_mut() {
        for signal in OMITTED_SIGNALS {
            signals.remove(*signal);
        }
    }
    entry
}

fn entry_named(body: &Value, name: &str) -> Value {
    body["files"]
        .as_array()
        .expect("files")
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("no entry named {name}"))
        .clone()
}

fn check_body(name: &str, golden: &Value, reply: &Reply) {
    let want = &golden["response"]["body"];
    if want == &json!("") {
        assert!(reply.body.is_empty(), "{name}: body {:?}", reply.text());
        return;
    }
    let (mut got, mut want) = (reply.json(), want.clone());
    normalize(&mut got);
    normalize(&mut want);
    assert_eq!(got, want, "{name}");
}

fn check(addr: SocketAddr, name: &str) {
    let golden = golden(name);
    let reply = send(addr, &golden);
    assert_eq!(
        u64::from(reply.status),
        golden["response"]["status"].as_u64().expect("status"),
        "{name}: status, body {:?}",
        reply.text()
    );
    check_headers(name, &golden, &reply);
    check_body(name, &golden, &reply);
}

#[test]
fn stub_routes_answer_like_their_goldens() {
    let world = World::new("stub");
    let (running, addr) = running(&world);
    for name in [
        "v0__api-key-usage",
        "v0__api-keys",
        "v0__auth-files__models",
        "v0__latest-version",
        "v0__logs.400",
        "v0__quota__providers",
        "v0__usage-queue",
        "v8__credentials__models",
        "v8__credentials__models.400",
        "v8__observability__logs.400",
        "v8__observability__logs__errors",
        "v8__observability__requests__in-flight",
        "v8__observability__usage__api-keys",
        "v8__observability__usage__queue",
        "v8__observability__usage__queue.400",
        "v8__plugins",
        "v8__server__latest-version",
    ] {
        check(addr, name);
    }
    running.stop();
}

#[test]
fn quota_fetch_is_refused_in_the_shape_upstream_uses_without_a_provider() {
    let world = World::new("quota-fetch");
    let (running, addr) = running(&world);
    // Upstream answers these without a quota provider; the v0 one is a POST, the v8 one a GET.
    let v0 = golden("v0__quota__fetch.501");
    let reply = send(addr, &v0);
    assert_eq!(reply.status, 501);
    check_body("v0__quota__fetch.501", &v0, &reply);
    let v8 = golden("v8__plugins__quota.404");
    let reply = send(addr, &v8);
    assert_eq!(reply.status, 404);
    check_body("v8__plugins__quota.404", &v8, &reply);
    running.stop();
}

#[test]
fn supported_routes_answer_like_their_goldens() {
    let world = World::new("supported");
    let (running, addr) = running(&world);
    for name in [
        "v0__config",
        "v0__debug",
        "v0__usage-statistics-enabled",
        "v8__config",
        "v8__server__server-id",
        "v8__credentials.lookup-miss",
    ] {
        check(addr, name);
    }
    running.stop();
}

fn check_account_list(addr: SocketAddr, name: &str) {
    let golden = golden(name);
    let reply = send(addr, &golden);
    assert_eq!(reply.status, 200, "{name}");
    check_headers(name, &golden, &reply);
    let body = reply.json();
    let want = &golden["response"]["body"];
    assert_eq!(body["observed_at"], want["observed_at"], "{name}");
    let names: Vec<_> = body["files"]
        .as_array()
        .expect("files")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name").to_owned())
        .collect();
    assert_eq!(
        names,
        ["claude-alice@example.com", "claude-bob@example.com"],
        "{name}: sorted by name"
    );

    let (mut ours, mut twin) = (
        entry_named(&body, "claude-alice@example.com"),
        without_omitted(entry_named(want, "claude-alice@example.com")),
    );
    normalize(&mut ours);
    normalize(&mut twin);
    assert_eq!(ours, twin, "{name}: alice");

    let mut twin = without_omitted(entry_named(want, "claude-disabled@example.com"));
    let fields = twin.as_object_mut().expect("entry");
    for key in ["id", "name"] {
        fields.insert(key.to_owned(), json!("claude-bob@example.com"));
    }
    fields.insert("label".to_owned(), json!("bob@example.com"));
    fields.insert("disabled".to_owned(), json!(false));
    fields.insert("status".to_owned(), json!("active"));
    let mut ours = entry_named(&body, "claude-bob@example.com");
    normalize(&mut ours);
    normalize(&mut twin);
    assert_eq!(ours, twin, "{name}: bob");
}

#[test]
fn account_lists_match_the_goldens_in_both_namespaces() {
    let world = World::new("lists");
    let (running, addr) = running(&world);
    check_account_list(addr, "v0__auth-files");
    check_account_list(addr, "v8__credentials");
    running.stop();
}

#[test]
fn pagination_and_lookups_follow_upstream() {
    let world = World::new("paging");
    let (running, addr) = running(&world);
    let paged_golden = golden("v8__credentials.paged");
    let paged = authed(addr, "GET", "/v8/management/credentials?page=1&page_size=1").json();
    let envelope = |value: &Value| {
        let mut keys: Vec<_> = value.as_object().expect("object").keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(
        envelope(&paged),
        envelope(&paged_golden["response"]["body"])
    );
    assert_eq!(paged["files"].as_array().expect("files").len(), 1);
    assert_eq!(
        (
            &paged["total"],
            &paged["page"],
            &paged["page_size"],
            &paged["has_more"]
        ),
        (&json!(2), &json!(1), &json!(1), &json!(true))
    );
    let last = authed(addr, "GET", "/v8/management/credentials?page=2&page_size=1").json();
    assert_eq!(last["has_more"], false);
    assert_eq!(last["files"][0]["name"], "claude-bob@example.com");
    let beyond = authed(addr, "GET", "/v8/management/credentials?page=9&page_size=1").json();
    assert_eq!(beyond["files"], json!([]));
    let bad = authed(addr, "GET", "/v8/management/credentials?page=0");
    assert_eq!(bad.status, 400);
    assert_eq!(
        bad.json(),
        json!({"error": "page must be a positive integer"})
    );
    let bad = authed(addr, "GET", "/v8/management/credentials?page_size=x");
    assert_eq!(
        bad.json(),
        json!({"error": "page_size must be a positive integer"})
    );

    let all = authed(addr, "GET", "/v0/management/auth-files").json();
    let index = all["files"][0]["auth_index"]
        .as_str()
        .expect("index")
        .to_owned();
    let by_index = authed(
        addr,
        "GET",
        &format!("/v0/management/auth-files?auth_index={index}"),
    )
    .json();
    assert_eq!(by_index["files"].as_array().expect("files").len(), 1);
    let by_name = authed(
        addr,
        "GET",
        "/v0/management/auth-files?name=claude-bob%40example.com",
    )
    .json();
    assert_eq!(by_name["files"][0]["label"], "bob@example.com");
    assert_ne!(
        index,
        all["files"][1]["auth_index"].as_str().expect("index"),
        "auth_index is unique per account"
    );
    running.stop();
}

#[test]
fn refusals_match_their_goldens() {
    let world = World::new("refused");
    let (running, addr) = running(&world);
    for name in ["refused__api-call", "refused__download", "refused__write"] {
        check(addr, name);
    }
    running.stop();
}

#[test]
fn auth_failures_match_their_goldens() {
    let world = World::new("auth");
    let (running, addr) = running(&world);
    check(addr, "auth__401-invalid-key");
    check(addr, "auth__401-missing-key");
    running.stop();

    let disabled =
        server::start(world.api(None), "127.0.0.1:0".parse().expect("addr")).expect("start");
    check(disabled.addr(), "auth__404-management-disabled");
    let bare = call(disabled.addr(), "GET", "/v0/management/auth-files", &[], "");
    assert_eq!((bare.status, bare.body.len()), (404, 0));
    disabled.stop();

    // A peer that is not loopback cannot be produced on a loopback socket, so use the handler directly.
    let golden = golden("auth__403-remote-disabled");
    let reply = in_process(
        &world.api(Some(KEY)),
        "192.0.2.7".parse().expect("ip"),
        "GET",
        "/v8/management/config",
        &[("Authorization", &format!("Bearer {KEY}"))],
    );
    assert_eq!(reply.status, 403);
    check_headers("auth__403-remote-disabled", &golden, &reply);
    check_body("auth__403-remote-disabled", &golden, &reply);
}

#[test]
fn both_key_headers_work_and_a_wrong_key_fails_on_both() {
    let world = World::new("keys");
    let (running, addr) = running(&world);
    let target = "/v0/management/debug";
    for headers in [
        vec![("Authorization", format!("Bearer {KEY}"))],
        vec![("Authorization", KEY.to_owned())],
        vec![("X-Management-Key", KEY.to_owned())],
        vec![
            ("Authorization", String::new()),
            ("X-Management-Key", KEY.to_owned()),
        ],
    ] {
        let headers: Vec<_> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        assert_eq!(
            call(addr, "GET", target, &headers, "").status,
            200,
            "{headers:?}"
        );
    }
    for headers in [
        vec![("Authorization", "Bearer nope")],
        vec![("X-Management-Key", "nope")],
        vec![("Authorization", "Bearer nope"), ("X-Management-Key", KEY)],
    ] {
        let reply = call(addr, "GET", target, &headers, "");
        assert_eq!(reply.status, 401, "{headers:?}");
        assert_eq!(reply.json(), json!({"error": "invalid management key"}));
    }
    for _ in 0..8 {
        call(addr, "GET", target, &[("Authorization", "Bearer nope")], "");
    }
    assert_eq!(authed(addr, "GET", target).status, 200);
    running.stop();
}

#[test]
fn responses_carry_the_cpa_headers_and_cors() {
    let world = World::new("headers");
    let (running, addr) = running(&world);
    let ok = authed(addr, "GET", "/v8/management/server/server-id");
    assert_eq!(ok.header("X-CPA-SERVER-ID"), Some(SERVER_ID));
    assert_eq!(ok.header("X-CPA-SUPPORT-PLUGIN"), Some("0"));
    assert_eq!(ok.header("Access-Control-Allow-Origin"), Some("*"));
    let denied = call(addr, "GET", "/v8/management/config", &[], "");
    assert_eq!(denied.header("X-CPA-SUPPORT-PLUGIN"), Some("0"));
    assert!(denied.header("X-CPA-VERSION").is_some());

    let preflight = call(
        addr,
        "OPTIONS",
        "/v8/management/credentials",
        &[
            ("Origin", "http://localhost:5173"),
            ("Access-Control-Request-Method", "GET"),
            ("Access-Control-Request-Headers", "authorization, x-custom"),
        ],
        "",
    );
    assert_eq!(preflight.status, 204);
    assert_eq!(preflight.header("Access-Control-Allow-Origin"), Some("*"));
    let allowed = preflight
        .header("Access-Control-Allow-Headers")
        .expect("allow headers");
    assert!(
        allowed.contains("Authorization") && allowed.contains("x-custom"),
        "{allowed}"
    );
    running.stop();
}

#[test]
fn head_is_served_like_get_without_a_body() {
    let world = World::new("head");
    let (running, addr) = running(&world);
    let reply = authed(addr, "HEAD", "/v0/management/debug");
    assert_eq!(reply.status, 200);
    assert!(reply.body.is_empty());
    running.stop();
}

#[test]
fn healthz_and_the_ui_page_need_no_key() {
    let world = World::new("ui");
    let (running, addr) = running(&world);
    let health = call(addr, "GET", "/healthz", &[], "");
    assert_eq!(
        (health.status, health.json()),
        (200, json!({"status": "ok"}))
    );
    let page = call(addr, "GET", "/management.html", &[], "");
    assert_eq!(page.status, 200);
    assert_eq!(page.text(), UI_HTML);
    assert_eq!(
        page.header("Content-Type"),
        Some("text/html; charset=utf-8")
    );
    running.stop();

    let mut api = world.api(Some(KEY));
    api.ui_path = None;
    let bare = server::start(api, "127.0.0.1:0".parse().expect("addr")).expect("start");
    assert_eq!(
        call(bare.addr(), "GET", "/management.html", &[], "").status,
        404
    );
    bare.stop();
    let mut api = world.api(Some(KEY));
    api.ui_path = Some(world.root.join("missing.html"));
    let missing = server::start(api, "127.0.0.1:0".parse().expect("addr")).expect("start");
    assert_eq!(
        call(missing.addr(), "GET", "/management.html", &[], "").status,
        404
    );
    missing.stop();
}

#[test]
fn upstream_routes_we_refuse_never_answer_with_a_bare_404() {
    let world = World::new("sweep");
    let (running, addr) = running(&world);
    let routes = [
        ("GET", "/v0/management/auth-files/download?name=x", 403),
        ("GET", "/v8/management/credentials/download?name=x", 403),
        ("POST", "/v0/management/api-call", 403),
        ("POST", "/v8/management/requests/api-call", 403),
        ("POST", "/v0/management/auth-files/refresh", 403),
        ("POST", "/v8/management/credentials/refresh", 403),
        ("POST", "/v8/management/credentials/verify", 403),
        ("POST", "/v8/management/oauth/import", 403),
        ("GET", "/v8/management/oauth/auth-url", 403),
        ("GET", "/v0/management/anthropic-auth-url", 403),
        ("GET", "/v0/management/get-auth-status", 403),
        ("POST", "/v0/management/oauth-callback", 403),
        ("POST", "/v0/management/vertex/import", 403),
        ("POST", "/v0/management/quota/reset", 403),
        ("POST", "/v0/management/reset-quota", 403),
        ("POST", "/v8/management/routing/cooldown/reset", 403),
        ("POST", "/v8/management/models/refresh", 403),
        (
            "POST",
            "/v8/management/routing/model-definitions/refresh",
            403,
        ),
        ("PUT", "/v0/management/usage-statistics-enabled", 403),
        ("PATCH", "/v0/management/usage-statistics-enabled", 403),
        (
            "PUT",
            "/v8/management/config/observability/usage/usage-statistics-enabled",
            403,
        ),
        ("GET", "/v8/management/plugins/store", 403),
        (
            "POST",
            "/v8/management/plugins/store/some-plugin/install",
            403,
        ),
        ("GET", "/v0/management/plugin-store", 403),
        ("POST", "/v0/management/quota/fetch", 501),
        ("POST", "/v8/management/plugins/some-plugin/quota", 404),
        ("GET", "/v0/management/config.yaml", 404),
        ("GET", "/v8/management/config.yaml", 404),
        ("PUT", "/v0/management/config.yaml", 404),
        ("PATCH", "/v0/management/auth-files/status", 405),
        ("PATCH", "/v8/management/credentials/status", 405),
        ("PATCH", "/v0/management/auth-files/fields", 405),
        ("POST", "/v0/management/auth-files", 405),
        ("DELETE", "/v0/management/auth-files", 405),
        ("POST", "/v8/management/credentials", 405),
        ("DELETE", "/v8/management/credentials", 405),
        ("PUT", "/v0/management/debug", 405),
        ("PUT", "/v0/management/proxy-url", 405),
        ("DELETE", "/v0/management/api-keys", 405),
        ("PUT", "/v8/management/config", 405),
        ("PATCH", "/v8/management/config", 405),
        ("DELETE", "/v8/management/plugins/some-plugin", 405),
        ("GET", "/v0/management/gemini-api-key", 200),
        ("GET", "/v0/management/claude-api-key", 200),
        ("GET", "/v0/management/proxy-url", 404),
        ("GET", "/v8/management/config/routing/strategy", 404),
        (
            "GET",
            "/v8/management/routing/model-definitions/claude",
            200,
        ),
        ("GET", "/v0/management/model-definitions/claude", 200),
        ("GET", "/v0/management/request-error-logs/some.log", 404),
        ("GET", "/v8/management/observability/logs/requests/abc", 404),
        ("GET", "/v0/management/request-log", 200),
    ];
    for (method, target, status) in routes {
        let reply = authed(addr, method, target);
        assert_eq!(
            reply.status,
            status,
            "{method} {target}: {:?}",
            reply.text()
        );
        assert_eq!(
            reply.header("Content-Type"),
            Some("application/json; charset=utf-8"),
            "{method} {target} must answer with a JSON body"
        );
        if status == 405 {
            assert_eq!(
                reply.header("Allow"),
                Some("GET, HEAD, OPTIONS"),
                "{method} {target}"
            );
        }
        if status >= 400 {
            assert!(reply.json()["error"].is_string(), "{method} {target}");
        }
    }
    running.stop();
}

#[test]
fn routes_upstream_does_not_have_and_model_paths_are_plainly_absent_or_refused() {
    let world = World::new("absent");
    let (running, addr) = running(&world);
    // `/usage` was removed upstream in v6.10.0, so a plain 404 matches.
    for target in [
        "/v0/management/usage",
        "/v8/management/usage",
        "/v0/management/credentials",
        "/nothing",
    ] {
        let reply = authed(addr, "GET", target);
        assert_eq!(reply.status, 404, "{target}");
        assert_eq!(
            reply.header("Content-Type"),
            Some("text/plain; charset=utf-8"),
            "{target}"
        );
    }
    for target in ["/v1/models", "/v1/messages", "/v1beta/models", "/v1"] {
        let reply = authed(addr, "POST", target);
        assert_eq!(reply.status, 404, "{target}");
        assert_eq!(reply.json()["code"], "not_supported");
    }
    running.stop();
}

#[test]
fn a_blocked_account_shows_its_cooldown_and_a_rolled_over_window_shows_nothing() {
    let world = World::new("blocked");
    world.record(
        "bob@example.com",
        UsageUpdate {
            windows: [(
                "five_hour".to_owned(),
                Window::new(1.0, 1_796_689_800 + 600),
            )]
            .into(),
            blocked_until: Some(1_796_689_800 + 600),
        },
        1_796_689_800 - 5,
    );
    let running =
        server::start(world.api(Some(KEY)), "127.0.0.1:0".parse().expect("addr")).expect("start");
    let v8 = authed(
        running.addr(),
        "GET",
        "/v8/management/credentials?name=claude-bob%40example.com",
    )
    .json();
    let bob = &v8["files"][0];
    assert_eq!(bob["status"], "error");
    assert_eq!(bob["unavailable"], true);
    assert_eq!(bob["quota_blocked"], true);
    assert_eq!(bob["recovery_stage"], "quota_blocked");
    assert_eq!(bob["next_retry_after"], "2026-12-08T00:40:00Z");
    assert_eq!(bob["cooldowns"][0]["remaining_seconds"], 600);
    assert_eq!(
        bob["quota"]["signals"]["Anthropic-Ratelimit-Unified-5h-Utilization"],
        "1"
    );
    running.stop();

    let mut late = world.api(Some(KEY));
    late.clock = || 1_797_100_000;
    let reply = in_process(
        &late,
        "127.0.0.1".parse().expect("ip"),
        "GET",
        "/v0/management/auth-files?name=claude-alice%40example.com",
        &[("X-Management-Key", KEY)],
    );
    let alice = &reply.json()["files"][0];
    assert_eq!(alice["quota"]["signals"], json!({}));
    assert!(alice["quota"].get("observed_at").is_none());
}

#[test]
fn nothing_from_inside_a_home_any_home_path_or_the_key_is_ever_served() {
    let world = World::new("leaks");
    let (running, addr) = running(&world);
    let root = world.root.display().to_string();
    let mut seen = String::new();
    for ns in ["v0", "v8"] {
        for sub in [
            "config",
            "debug",
            "api-keys",
            "usage-queue",
            "api-key-usage",
            "plugins",
            "latest-version",
            "auth-files",
            "credentials",
            "server/server-id",
            "quota/providers",
            "logs",
        ] {
            let reply = authed(addr, "GET", &format!("/{ns}/management/{sub}"));
            seen.push_str(&reply.text());
            for (name, value) in &reply.headers {
                seen.push_str(&format!("{name}: {value}\n"));
            }
        }
    }
    let page = call(addr, "GET", "/management.html", &[], "");
    assert!(
        !seen.contains(&root),
        "a path under the sandbox root leaked"
    );
    for forbidden in [
        KEY,
        support::HOME_SENTINEL,
        "homes",
        "notes.txt",
        "binary",
        "/nonexistent",
        "email",
        "token",
        "Bearer",
    ] {
        assert!(!seen.contains(forbidden), "`{forbidden}` leaked");
    }
    assert_eq!(page.status, 200);
    running.stop();
}

#[test]
fn the_entry_has_exactly_the_contract_fields_and_never_a_path() {
    let world = World::new("fields");
    let (running, addr) = running(&world);
    let body = authed(addr, "GET", "/v0/management/auth-files").json();
    let entry = body["files"][0].as_object().expect("entry");
    let mut keys: Vec<&str> = entry.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "account_type",
            "auth_index",
            "cooldowns",
            "disabled",
            "failed",
            "id",
            "label",
            "name",
            "provider",
            "quota",
            "recent_requests",
            "runtime_only",
            "size",
            "source",
            "status",
            "status_message",
            "success",
            "type",
            "unavailable",
        ]
    );
    for forbidden in [
        "path",
        "attributes",
        "metadata",
        "quota_probe",
        "account",
        "email",
        "id_token",
    ] {
        assert!(!entry.contains_key(forbidden), "{forbidden}");
    }
    let signals: &Map<String, Value> = entry["quota"]["signals"].as_object().expect("signals");
    let mut names: Vec<&str> = signals.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "Anthropic-Ratelimit-Unified-5h-Reset",
            "Anthropic-Ratelimit-Unified-5h-Utilization",
            "Anthropic-Ratelimit-Unified-7d-Reset",
            "Anthropic-Ratelimit-Unified-7d-Utilization",
        ]
    );
    running.stop();
}

const API_CALL_V0: &str = "/v0/management/api-call";

/// A usage read as T3's reader sends it: the placeholder, never a token.
fn usage_read(index: &str, url: &str) -> String {
    json!({
        "auth_index": index,
        "method": "GET",
        "url": url,
        "header": {"Authorization": "Bearer $TOKEN$", "X-Probe": "HEADER-SENTINEL"},
    })
    .to_string()
}

fn api_call(addr: SocketAddr, target: &str, body: &str) -> Reply {
    call(
        addr,
        "POST",
        target,
        &[("Authorization", &format!("Bearer {KEY}"))],
        body,
    )
}

fn usage_body(reply: &Reply) -> Value {
    assert_eq!(reply.status, 200, "{}", reply.text());
    let reply = reply.json();
    assert_eq!(reply["status_code"], 200);
    let body = reply["body"].as_str().expect("body is a JSON string");
    serde_json::from_str(body).expect("body is JSON")
}

#[test]
fn api_call_answers_a_claude_usage_read_from_recorded_windows() {
    let world = World::new("api-call-claude");
    let (running, addr) = running(&world);
    let alice = auth_index("claude", "alice@example.com");
    for target in [API_CALL_V0, "/v8/management/requests/api-call"] {
        let reply = api_call(
            addr,
            target,
            &usage_read(&alice, "https://host.invalid/v1/usage"),
        );
        assert!(!reply.text().contains("HEADER-SENTINEL"));
        assert_eq!(
            usage_body(&reply),
            json!({
                "five_hour": {"utilization": 42.0, "resets_at": "2026-12-08T01:30:00Z"},
                "seven_day": {"utilization": 53.0, "resets_at": "2026-12-12T00:30:00Z"},
            })
        );
    }
    let bob = auth_index("claude", "bob@example.com");
    let reply = api_call(
        addr,
        API_CALL_V0,
        &usage_read(&bob, "https://host.invalid/v1/usage"),
    );
    assert_eq!(usage_body(&reply), json!({}));
    running.stop();
}

#[test]
fn api_call_never_reads_the_request_header() {
    let world = World::new("api-call-header");
    let (running, addr) = running(&world);
    let read = usage_read(
        &auth_index("claude", "alice@example.com"),
        "https://host.invalid/v1/usage",
    );
    let mut headerless: Value = serde_json::from_str(&read).expect("usage read");
    headerless.as_object_mut().expect("object").remove("header");
    for target in [API_CALL_V0, "/v8/management/requests/api-call"] {
        let with = api_call(addr, target, &read);
        let without = api_call(addr, target, &headerless.to_string());
        assert_eq!((with.status, with.text()), (without.status, without.text()));
    }
    running.stop();
}

#[test]
fn api_call_answers_a_codex_usage_read_from_the_recorded_primary_window() {
    let world = World::new("api-call-codex");
    let home = world.root.join("homes").join("carol@example.com");
    fs::create_dir_all(&home).expect("create home");
    let config = fs::read_to_string(&world.paths.config_file).expect("read config");
    let config = config.replace(
        "[codex]\ndefault_account = false",
        &format!(
            "[codex]\nbinary = '/nonexistent/codex'\nhomes = ['{}']",
            home.display()
        ),
    );
    fs::write(&world.paths.config_file, config).expect("write config");
    Store::new(&world.paths.state_dir, "codex")
        .update(
            &AccountId::new("carol@example.com"),
            UsageUpdate {
                windows: [("primary".to_owned(), Window::new(0.73, 1_796_693_400))].into(),
                blocked_until: None,
            },
            1_796_689_800 - 2,
        )
        .expect("record usage");
    let (running, addr) = running(&world);
    let carol = auth_index("codex", "carol@example.com");
    let reply = api_call(
        addr,
        API_CALL_V0,
        &usage_read(&carol, "https://host.invalid/v1/usage"),
    );
    assert_eq!(
        usage_body(&reply),
        json!({"rate_limit": {"primary_window": {"used_percent": 73.0, "reset_at": 1_796_693_400}}})
    );
    running.stop();
}

#[test]
fn api_call_reports_a_window_that_has_reset_as_unused() {
    let world = World::new("api-call-expired");
    world.record(
        "alice@example.com",
        UsageUpdate {
            windows: [("five_hour".to_owned(), Window::new(0.9, 1_796_689_800))].into(),
            blocked_until: None,
        },
        1_796_689_800 - 5,
    );
    let (running, addr) = running(&world);
    let alice = auth_index("claude", "alice@example.com");
    let reply = api_call(
        addr,
        API_CALL_V0,
        &usage_read(&alice, "https://host.invalid/v1/usage"),
    );
    let body = usage_body(&reply);
    assert_eq!(
        body["five_hour"],
        json!({"utilization": 0.0, "resets_at": null})
    );
    assert_eq!(body["seven_day"]["utilization"], 53.0);
    running.stop();
}

#[test]
fn api_call_refuses_what_it_cannot_answer_from_recorded_state() {
    let world = World::new("api-call-refused");
    let (running, addr) = running(&world);
    let alice = auth_index("claude", "alice@example.com");
    let refused = |body: String| {
        let reply = api_call(addr, API_CALL_V0, &body);
        assert_eq!(reply.status, 403, "{body}");
        assert_eq!(reply.json()["code"], "read_only");
    };
    refused(usage_read(&alice, "https://host.invalid/v1/credits"));
    refused(usage_read(&alice, "https://host.invalid/v1/usage/consume"));
    refused(usage_read(
        &alice,
        "https://host.invalid/v1/other?next=/usage",
    ));
    refused(usage_read(&alice, "https://host.invalid/v1/usage").replace("GET", "POST"));
    refused("not json".to_owned());
    refused(String::new());

    let reply = api_call(
        addr,
        API_CALL_V0,
        &usage_read("0000000000000000", "https://h.invalid/usage"),
    );
    assert_eq!(reply.status, 404);
    assert_eq!(
        reply.json()["error"],
        "auth credential not found for auth_index"
    );

    let put = call(
        addr,
        "PUT",
        API_CALL_V0,
        &[("Authorization", &format!("Bearer {KEY}"))],
        &usage_read(&alice, "https://host.invalid/v1/usage"),
    );
    assert_eq!(put.status, 403);
    running.stop();
}

#[test]
fn a_request_body_past_the_size_limit_is_cut_off() {
    let world = World::new("api-call-long");
    let (running, addr) = running(&world);
    let read = usage_read(
        &auth_index("claude", "alice@example.com"),
        "https://host.invalid/v1/usage",
    );
    let padded = |spaces: usize| {
        api_call(addr, API_CALL_V0, &format!("{}{read}", " ".repeat(spaces))).status
    };
    assert_eq!(padded(1024), 200);
    assert_eq!(padded(1 << 20), 403);
    running.stop();
}

#[test]
fn a_world_leaves_no_folder_behind() {
    let world = World::new("gone");
    let root = world.root.clone();
    assert!(root.join("homes").is_dir());
    drop(world);
    assert!(!root.exists(), "{} is left", root.display());
}

#[test]
fn a_world_of_a_test_that_panics_leaves_no_folder_behind() {
    let mut root = PathBuf::new();
    let test = std::panic::AssertUnwindSafe(|| {
        let world = World::new("panic");
        root.clone_from(&world.root);
        assert!(root.is_dir());
        std::panic::resume_unwind(Box::new("the test failed"));
    });
    let panic = std::panic::catch_unwind(test).expect_err("a panic");
    assert_eq!(panic.downcast_ref(), Some(&"the test failed"));
    assert!(!root.exists(), "{} is left", root.display());
}
