//! End-to-end check of the release messages (issue #156, part 2): the messages the server sends to
//! an endpoint, the retries, the admin routes and their limits.
//!
//! The tests check:
//! 1. The messages for a release, a new release, a preliminary release and an obsolete item, with
//!    the signatures, the feed entries and the delivery records.
//! 2. The retries after an HTTP 500 answer, the failed state, the retry route, the test message,
//!    a 404 answer to the test, the secret change and the switch that turns an endpoint off.
//! 3. The kinds each endpoint gets, and that a new endpoint gets no old rows.
//! 4. The admin routes: an org admin only, the answers for unknown ids, the checks on input, the
//!    audit trail, and the other organization.
//!
//! The file also has one plain test with no server: the signature of the Standard Webhooks vector.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE            (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_HOOK_BIND       (where the test receiver listens; default 127.0.0.1:0, a free port)
//!   PDM_E2E_HOOK_HOST       (the host name the server uses for the receiver; default 127.0.0.1)
//!   PDM_E2E_SECRET_STATE    (optional: sealed or plain. Each new endpoint must show this state.)
//!   PDM_E2E_OTHER_ORG_TOKEN (optional: an admin of a second organization. Without it, the
//!   cross-organization checks are left out.)
//!
//! Run it one test at a time (`--test-threads 1`) against a disposable server. Its settings are
//! `PDM_RELEASE_MESSAGES_ALLOW_HTTP=1`, `PDM_RELEASE_MESSAGES_POLL_SECS=1`,
//! `PDM_RELEASE_MESSAGES_RETRY_SECS=1` and `PDM_RELEASE_MESSAGES_MAX_ATTEMPTS=3`.
//! The tests turn the release approval off, and they create users, projects and items.

mod common;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::StatusCode as HookStatus;
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{admin_token, base, client, enabled, item_with_version, send, upload, user_with_role};
use hmac::{Hmac, Mac};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// The release message kinds an endpoint can take, in the contract's order.
const ALL: [&str; 4] = [
    "release.published",
    "release.superseded",
    "release.drawings",
    "item.obsoleted",
];

/// Every test of this file holds this lock for its whole run. The drawing PDF setting is
/// organization-wide, the endpoints of the other tests take every kind, and `cargo test` runs the
/// tests of one binary at the same time.
static ORG_SETTINGS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ── The test receiver ──────────────────────────────────────────────────────

#[derive(Clone)]
struct Hook {
    base_url: String,
    got: Arc<Mutex<Vec<Got>>>,
    answers: Arc<Mutex<HashMap<String, u16>>>,
}

#[derive(Clone, Debug)]
struct Got {
    name: String,
    /// The header names in lower case.
    headers: HashMap<String, String>,
    body: String,
}

impl Got {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map(String::as_str).unwrap_or("")
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("the body is JSON")
    }
}

impl Hook {
    /// Every message the receiver got on `name`, in arrival order.
    fn all_on(&self, name: &str) -> Vec<Got> {
        self.got
            .lock()
            .expect("the receiver lock")
            .iter()
            .filter(|g| g.name == name)
            .cloned()
            .collect()
    }

    /// The answer status for `name` from now on.
    fn set_answer(&self, name: &str, code: u16) {
        self.answers
            .lock()
            .expect("the answer lock")
            .insert(name.to_string(), code);
    }

    /// Wait until at least `count` messages on `name` match `pred`, else panic with what arrived.
    async fn wait_for(
        &self,
        name: &str,
        pred: impl Fn(&Got) -> bool,
        count: usize,
        secs: u64,
    ) -> Vec<Got> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let found: Vec<Got> = self
                .got
                .lock()
                .expect("the receiver lock")
                .iter()
                .filter(|g| g.name == name && pred(g))
                .cloned()
                .collect();
            if found.len() >= count {
                return found;
            }
            if Instant::now() >= deadline {
                let arrived: Vec<String> = self
                    .all_on(name)
                    .iter()
                    .map(|g| format!("{}: {}", g.header("x-foundrypdm-kind"), g.body))
                    .collect();
                panic!(
                    "fewer than {count} matching messages on {name} after {secs} s; arrived: {arrived:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

async fn receive(
    State(hook): State<Hook>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: String,
) -> HookStatus {
    let headers: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    hook.got.lock().expect("the receiver lock").push(Got {
        name: name.clone(),
        headers,
        body,
    });
    let code = hook
        .answers
        .lock()
        .expect("the answer lock")
        .get(&name)
        .copied()
        .unwrap_or(200);
    HookStatus::from_u16(code).expect("a status code")
}

async fn start_hook() -> Hook {
    let bind = std::env::var("PDM_E2E_HOOK_BIND").unwrap_or_else(|_| "127.0.0.1:0".into());
    let host = std::env::var("PDM_E2E_HOOK_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .unwrap_or_else(|e| panic!("bind the test receiver on {bind}: {e}"));
    let port = listener.local_addr().expect("the bound address").port();
    let hook = Hook {
        base_url: format!("http://{host}:{port}"),
        got: Arc::new(Mutex::new(Vec::new())),
        answers: Arc::new(Mutex::new(HashMap::new())),
    };
    let app = Router::new()
        .route("/hook/{name}", post(receive))
        .with_state(hook.clone());
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("the test receiver runs")
    });
    hook
}

// ── Signatures ─────────────────────────────────────────────────────────────

/// The Standard Webhooks signature for an id, a timestamp and a body: "v1," and the base64 of the
/// HMAC-SHA256 of "<id>.<timestamp>.<body>", keyed with the decoded secret.
fn expected_signature(secret: &str, id: &str, ts: &str, body: &str) -> String {
    let raw = secret.strip_prefix("whsec_").expect("a whsec_ secret");
    let key = STANDARD.decode(raw).expect("the secret is base64");
    let mut mac = <Hmac<Sha256>>::new_from_slice(&key).expect("an HMAC key");
    mac.update(format!("{id}.{ts}.{body}").as_bytes());
    format!("v1,{}", STANDARD.encode(mac.finalize().into_bytes()))
}

/// Check one received message on its own: the signature, the time, the headers and the body.
fn check_signature(secret: &str, got: &Got) {
    let id = got.header("webhook-id");
    let ts = got.header("webhook-timestamp");
    let sig = got.header("webhook-signature");
    let expected = expected_signature(secret, id, ts, &got.body);
    assert!(
        sig.split(' ').any(|s| s == expected),
        "the signature {sig} does not match {expected}"
    );
    let sent: i64 = ts.parse().expect("the timestamp is Unix seconds");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs() as i64;
    assert!(
        (now - sent).abs() <= 300,
        "the timestamp is {sent}, now is {now}"
    );
    assert_eq!(got.header("idempotency-key"), id, "the idempotency key");
    let body = got.json();
    assert_eq!(body["id"], json!(id), "the body id is the message id");
    assert_eq!(
        body["type"],
        json!(got.header("x-foundrypdm-kind")),
        "the body type"
    );
    assert!(
        Uuid::parse_str(got.header("x-foundrypdm-delivery")).is_ok(),
        "the delivery id is a UUID: {:?}",
        got.headers
    );
    assert!(
        got.header("content-type").starts_with("application/json"),
        "the content type: {:?}",
        got.headers
    );
}

#[test]
fn signature_check_matches_the_standard_vector() {
    let sig = expected_signature(
        "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
        "msg_p5jXN8AQM9LWM0D4loKWxJek",
        "1614265330",
        "{\"test\": 2432232314}",
    );
    assert_eq!(sig, "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=");
}

// ── Helpers ────────────────────────────────────────────────────────────────

fn kind_of(g: &Got) -> &str {
    g.header("x-foundrypdm-kind")
}

/// The `data` object of a message.
fn data(g: &Got) -> Value {
    g.json()["data"].clone()
}

/// The item a message is about: `data.item_id`, or the item of its release.
fn message_item(g: &Got) -> String {
    let d = data(g);
    d["item_id"]
        .as_str()
        .or_else(|| d["release"]["item_id"].as_str())
        .unwrap_or("")
        .to_string()
}

async fn project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("messages-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    v["project"]["id"].as_str().expect("project id").to_string()
}

async fn set_gate(c: &Client, on: bool) {
    let (s, _) = send(
        c,
        Method::PUT,
        "/settings/release-approval",
        &admin_token(),
        Some(json!({ "require_approval_on_release": on })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "set release approval to {on}");
}

/// A new endpoint for the receiver's `name`: (endpoint id, secret). Checks the answer.
async fn add_endpoint(c: &Client, hook: &Hook, name: &str, kinds: &[&str]) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        "/release-messages/endpoints",
        &admin_token(),
        Some(json!({
            "url": format!("{}/hook/{name}", hook.base_url),
            "kinds": kinds,
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "create endpoint {name}: {s} {v}");
    let secret = v["secret"].as_str().expect("the secret").to_string();
    assert!(secret.starts_with("whsec_"), "the secret prefix: {secret}");
    let ep = &v["endpoint"];
    assert!(
        ep.get("secret").is_none(),
        "the endpoint holds no secret: {ep}"
    );
    let want: Vec<&str> = ALL.iter().copied().filter(|k| kinds.contains(k)).collect();
    assert_eq!(ep["kinds"], json!(want), "the kinds: {ep}");
    assert_eq!(ep["enabled"], json!(true), "a new endpoint is on: {ep}");
    if let Some(state) = std::env::var("PDM_E2E_SECRET_STATE")
        .ok()
        .filter(|s| !s.is_empty())
    {
        assert_eq!(ep["secret_state"], json!(state), "the secret state: {ep}");
    }
    let id = ep["id"].as_str().expect("endpoint id").to_string();
    (id, secret)
}

async fn delete_endpoint(c: &Client, endpoint: &str) {
    let (s, v) = send(
        c,
        Method::DELETE,
        &format!("/release-messages/endpoints/{endpoint}"),
        &admin_token(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "delete endpoint {endpoint}: {s} {v}");
}

/// Release an item as `kind`: the revision id.
async fn release(c: &Client, token: &str, item: &str, kind: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/release"),
        token,
        Some(json!({ "kind": kind })),
    )
    .await;
    assert!(s.is_success(), "release {kind} of {item}: {s} {v}");
    v["revision"]["id"]
        .as_str()
        .expect("revision id")
        .to_string()
}

/// Check out an item, check in new bytes as its next version, and undo the checkout.
async fn new_version(c: &Client, token: &str, item: &str) {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout {item}: {s} {v}");
    let (s, blob) = upload(
        c,
        token,
        format!("version {} of {item}", Uuid::new_v4()).into_bytes(),
    )
    .await;
    assert!(s.is_success(), "upload: {s} {blob}");
    let (_, detail) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    let versions = detail["versions"].as_array().cloned().unwrap_or_default();
    let latest = versions
        .iter()
        .max_by_key(|v| v["seq"].as_i64().unwrap_or(0))
        .expect("the item has a version")
        .clone();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({
            "sha256": blob["blob"]["sha256"],
            "filename": format!("part-{item}-{}.step", versions.len() + 1),
            "base_version": latest["seq"],
        })),
    )
    .await;
    assert!(s.is_success(), "checkin {item}: {s} {v}");
    let _ = send(
        c,
        Method::DELETE,
        &format!("/items/{item}/checkout"),
        token,
        None,
    )
    .await;
}

/// The feed entry of one release, from `GET /releases/{id}`.
async fn feed_entry(c: &Client, token: &str, revision: &str) -> Value {
    let (s, v) = send(
        c,
        Method::GET,
        &format!("/releases/{revision}"),
        token,
        None,
    )
    .await;
    assert!(s.is_success(), "feed entry {revision}: {s} {v}");
    v
}

/// The delivery list of an endpoint, with an optional status filter.
async fn deliveries_of(
    c: &Client,
    token: &str,
    endpoint: &str,
    status: Option<&str>,
) -> Vec<Value> {
    let mut path = format!("/release-messages/deliveries?endpoint_id={endpoint}");
    if let Some(s) = status {
        path.push_str(&format!("&status={s}"));
    }
    let (s, v) = send(c, Method::GET, &path, token, None).await;
    assert!(s.is_success(), "deliveries of {endpoint}: {s} {v}");
    v["deliveries"].as_array().cloned().unwrap_or_default()
}

/// Wait until a delivery of the endpoint matches `ok`, and return it.
async fn wait_delivery(
    c: &Client,
    token: &str,
    endpoint: &str,
    status: Option<&str>,
    secs: u64,
    ok: impl Fn(&Value) -> bool,
) -> Value {
    for _ in 0..(secs * 2) {
        let found = deliveries_of(c, token, endpoint, status).await;
        if let Some(d) = found.into_iter().find(|d| ok(d)) {
            return d;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("no delivery of {endpoint} matched after {secs} s");
}

/// A service account and its first token: (account id, token value).
async fn service_account(c: &Client, key: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        "/service-accounts",
        &admin_token(),
        Some(json!({ "name": format!("erp-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create service account: {s} {v}");
    let id = v["service_account"]["id"]
        .as_str()
        .expect("account id")
        .to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/service-accounts/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "erp-token" })),
    )
    .await;
    assert!(s.is_success(), "issue token: {s} {v}");
    let token = v["token"].as_str().expect("token").to_string();
    (id, token)
}

/// The audit events of the organization, newest first.
async fn audit_events(c: &Client, token: &str) -> Vec<Value> {
    let (s, v) = send(c, Method::GET, "/audit?limit=200", token, None).await;
    assert!(s.is_success(), "audit: {s} {v}");
    v["events"].as_array().cloned().unwrap_or_default()
}

/// The token of a second organization's admin, for the cross-organization checks. `None` when
/// `PDM_E2E_OTHER_ORG_TOKEN` is not set: those checks are then left out.
fn other_org_token() -> Option<String> {
    std::env::var("PDM_E2E_OTHER_ORG_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
}

// ── 1. The messages for a release, a new release and an obsolete item ──────

#[tokio::test]
#[ignore]
async fn e2e_messages_for_release_supersede_and_obsolete() {
    let _settings = ORG_SETTINGS.lock().await;
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let hook = start_hook().await;
    let name = format!("a-{key}");
    let (a, a_secret) = add_endpoint(&c, &hook, &name, &ALL).await;
    let proj = project(&c, &admin, &key).await;
    let (item, _v1) = item_with_version(&c, &admin, &proj, "Messages panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;

    // R1: one release.published of R1, with the feed entry of R1.
    let r1 = release(&c, &ed, &item, "production").await;
    let msgs = hook
        .wait_for(
            &name,
            |g| kind_of(g) == "release.published" && data(g)["release_id"] == json!(r1),
            1,
            60,
        )
        .await;
    check_signature(&a_secret, &msgs[0]);
    assert_eq!(kind_of(&msgs[0]), "release.published");
    let direct = feed_entry(&c, &admin, &r1).await;
    assert_eq!(
        data(&msgs[0])["release"],
        direct,
        "the message holds the feed entry of R1"
    );
    assert!(
        data(&msgs[0])["release"]["bom"].is_object(),
        "the release entry in the message has the bom key"
    );

    // R2 supersedes R1: a published message of R2, and a superseded message of R1.
    new_version(&c, &admin, &item).await;
    let r2 = release(&c, &ed, &item, "production").await;
    let published2 = hook
        .wait_for(
            &name,
            |g| kind_of(g) == "release.published" && data(g)["release_id"] == json!(r2),
            1,
            60,
        )
        .await;
    let superseded = hook
        .wait_for(
            &name,
            |g| kind_of(g) == "release.superseded" && data(g)["release_id"] == json!(r1),
            1,
            60,
        )
        .await;
    check_signature(&a_secret, &published2[0]);
    check_signature(&a_secret, &superseded[0]);
    assert_eq!(data(&superseded[0])["superseded_by"], json!(r2));
    assert_eq!(
        data(&superseded[0])["release"]["state"],
        json!("superseded")
    );

    // P1 is preliminary and supersedes nothing: no superseded message names R2 or P1 after it.
    new_version(&c, &admin, &item).await;
    let p1 = release(&c, &ed, &item, "preliminary").await;
    let pub_p1 = hook
        .wait_for(
            &name,
            |g| kind_of(g) == "release.published" && data(g)["release_id"] == json!(p1),
            1,
            60,
        )
        .await;
    check_signature(&a_secret, &pub_p1[0]);
    assert_eq!(data(&pub_p1[0])["release"]["kind"], json!("preliminary"));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let all = hook.all_on(&name);
    assert!(
        !all.iter()
            .any(|g| kind_of(g) == "release.superseded" && data(g)["release_id"] == json!(r2)),
        "no superseded message names R2 as the older release"
    );
    assert!(
        !all.iter()
            .any(|g| kind_of(g) == "release.superseded" && data(g)["superseded_by"] == json!(p1)),
        "no superseded message names P1 as the newer release"
    );

    // The item goes obsolete: one item.obsoleted with its three releases, oldest first.
    let (s, v) = send(
        &c,
        Method::PATCH,
        &format!("/items/{item}/lifecycle"),
        &ed,
        Some(json!({ "state": "obsolete" })),
    )
    .await;
    assert!(s.is_success(), "obsolete: {s} {v}");
    let obsoleted = hook
        .wait_for(
            &name,
            |g| kind_of(g) == "item.obsoleted" && data(g)["item_id"] == json!(item),
            1,
            60,
        )
        .await;
    check_signature(&a_secret, &obsoleted[0]);
    let releases = data(&obsoleted[0])["releases"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let ids: Vec<Value> = releases.iter().map(|r| r["id"].clone()).collect();
    assert_eq!(ids, vec![json!(r1), json!(r2), json!(p1)], "{releases:?}");
    assert!(
        releases.iter().all(|r| r["state"] == json!("obsolete")),
        "every release is obsolete: {releases:?}"
    );

    // Five messages, each delivered on its first try.
    let mut deliveries = Vec::new();
    for _ in 0..60 {
        deliveries = deliveries_of(&c, &admin, &a, None).await;
        if deliveries.len() == 5 && deliveries.iter().all(|d| d["status"] == json!("delivered")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(deliveries.len(), 5, "{deliveries:?}");
    for d in &deliveries {
        assert_eq!(d["status"], json!("delivered"), "{d}");
        assert_eq!(d["attempts"], json!(1), "{d}");
        assert_eq!(d["last_error"], json!(""), "{d}");
        assert!(d.get("body").is_none(), "a delivery holds no body: {d}");
    }
    let delivery_ids: HashSet<String> = deliveries
        .iter()
        .map(|d| d["id"].as_str().unwrap_or("").to_string())
        .collect();
    let all = hook.all_on(&name);
    assert_eq!(all.len(), 5, "five messages on A: {:?}", all.len());
    for g in &all {
        assert!(
            delivery_ids.contains(g.header("x-foundrypdm-delivery")),
            "the message names one of its deliveries: {:?}",
            g.headers
        );
    }
    let webhook_ids: HashSet<&str> = all.iter().map(|g| g.header("webhook-id")).collect();
    assert_eq!(webhook_ids.len(), 5, "each message has its own webhook-id");

    delete_endpoint(&c, &a).await;
    set_gate(&c, false).await;
}

// ── 2. Retries, the retry route, the test message and the secret ───────────

#[tokio::test]
#[ignore]
async fn e2e_messages_retry_then_fail_then_retry_route() {
    let _settings = ORG_SETTINGS.lock().await;
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let hook = start_hook().await;
    let name = format!("b-{key}");
    hook.set_answer(&name, 500);
    let (b, b_secret) = add_endpoint(&c, &hook, &name, &["release.published"]).await;
    let proj = project(&c, &admin, &key).await;
    let (item, _v1) = item_with_version(&c, &admin, &proj, "Retry panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;

    // The first three tries get 500. They share one message id, one key and one delivery.
    let r = release(&c, &ed, &item, "production").await;
    let msgs = hook
        .wait_for(
            &name,
            |g| kind_of(g) == "release.published" && data(g)["release_id"] == json!(r),
            3,
            60,
        )
        .await;
    let wid = msgs[0].header("webhook-id").to_string();
    let idem = msgs[0].header("idempotency-key").to_string();
    let did = msgs[0].header("x-foundrypdm-delivery").to_string();
    for g in &msgs {
        check_signature(&b_secret, g);
        assert_eq!(g.header("webhook-id"), wid.as_str(), "the same message id");
        assert_eq!(g.header("idempotency-key"), idem.as_str(), "the same key");
        assert_eq!(
            g.header("x-foundrypdm-delivery"),
            did.as_str(),
            "the same delivery"
        );
    }

    // After three tries the delivery is failed, with the last status and error.
    let failed = wait_delivery(&c, &admin, &b, Some("failed"), 30, |d| {
        d["attempts"] == json!(3)
            && d["last_status"] == json!(500)
            && d["last_error"] == json!("HTTP 500")
    })
    .await;
    assert_eq!(
        failed["id"],
        json!(did),
        "the failed delivery is the message's delivery"
    );

    // No try after failed.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(hook.all_on(&name).len(), 3, "still exactly three messages");

    // The retry route sets it to pending again. The next try delivers it.
    hook.set_answer(&name, 200);
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/release-messages/deliveries/{did}/retry"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "retry: {s} {v}");
    assert_eq!(v["delivery"]["status"], json!("pending"), "{v}");
    assert_eq!(v["delivery"]["attempts"], json!(0), "{v}");
    let more = hook
        .wait_for(&name, |g| g.header("webhook-id") == wid.as_str(), 4, 60)
        .await;
    check_signature(&b_secret, more.last().expect("a fourth message"));
    wait_delivery(&c, &admin, &b, None, 30, |d| {
        d["id"] == json!(did) && d["status"] == json!("delivered") && d["attempts"] == json!(1)
    })
    .await;

    // The retry route refuses a delivery that is not failed.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/release-messages/deliveries/{did}/retry"),
        &admin,
        None,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "retry a delivered message: {s} {v}"
    );
    assert_eq!(v["error"]["reason"], json!("delivery_not_failed"), "{v}");

    // The test message reaches the endpoint, and the answer says so.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/release-messages/endpoints/{b}/test"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "test: {s} {v}");
    assert_eq!(v["delivered"], json!(true), "{v}");
    assert_eq!(v["status"], json!(200), "{v}");
    assert_eq!(v["error"], json!(""), "{v}");
    let t1 = hook
        .wait_for(&name, |g| kind_of(g) == "endpoint.test", 1, 10)
        .await;
    check_signature(&b_secret, &t1[0]);
    assert_eq!(data(&t1[0])["endpoint_id"], json!(b));

    // A new secret: the test message signs with it, and the old secret no longer matches.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/release-messages/endpoints/{b}/secret"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "new secret: {s} {v}");
    let secret2 = v["secret"].as_str().expect("the new secret").to_string();
    assert!(secret2.starts_with("whsec_"), "{secret2}");
    assert_ne!(secret2, b_secret, "the secret changes");
    assert!(v["endpoint"].get("secret").is_none(), "{v}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/release-messages/endpoints/{b}/test"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "test after the new secret: {s} {v}");
    assert_eq!(v["delivered"], json!(true), "{v}");
    let t2 = hook
        .wait_for(&name, |g| kind_of(g) == "endpoint.test", 2, 10)
        .await;
    let last = t2.last().expect("the second test message");
    check_signature(&secret2, last);
    let old_expected = expected_signature(
        &b_secret,
        last.header("webhook-id"),
        last.header("webhook-timestamp"),
        &last.body,
    );
    assert!(
        !last
            .header("webhook-signature")
            .split(' ')
            .any(|s| s == old_expected.as_str()),
        "the old secret does not sign the new message"
    );

    // An answer of 404 is a failed test, and the test route does not retry.
    hook.set_answer(&name, 404);
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/release-messages/endpoints/{b}/test"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "test with 404: {s} {v}");
    assert_eq!(v["delivered"], json!(false), "{v}");
    assert_eq!(v["status"], json!(404), "{v}");
    assert_eq!(v["error"], json!("HTTP 404"), "{v}");

    // A switched-off endpoint gets no message and no delivery for a new release.
    let (s, v) = send(
        &c,
        Method::PATCH,
        &format!("/release-messages/endpoints/{b}"),
        &admin,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "switch off: {s} {v}");
    assert_eq!(v["endpoint"]["enabled"], json!(false), "{v}");
    let messages_before = hook.all_on(&name).len();
    let deliveries_before = deliveries_of(&c, &admin, &b, None).await.len();
    let (item2, _v2) = item_with_version(&c, &admin, &proj, "Off panel").await;
    release(&c, &ed, &item2, "production").await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        hook.all_on(&name).len(),
        messages_before,
        "the switched-off endpoint got no message"
    );
    assert_eq!(
        deliveries_of(&c, &admin, &b, None).await.len(),
        deliveries_before,
        "the switched-off endpoint got no delivery"
    );

    delete_endpoint(&c, &b).await;
    set_gate(&c, false).await;
}

// ── 3. Each endpoint gets only its kinds, and no old rows ──────────────────

#[tokio::test]
#[ignore]
async fn e2e_messages_go_only_to_the_kinds_of_each_endpoint() {
    let _settings = ORG_SETTINGS.lock().await;
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let hook = start_hook().await;
    let c_name = format!("c-{key}");
    let d_name = format!("d-{key}");
    let e_name = format!("e-{key}");
    let (c_ep, _c_secret) = add_endpoint(&c, &hook, &c_name, &["release.published"]).await;
    let (d_ep, _d_secret) = add_endpoint(
        &c,
        &hook,
        &d_name,
        &["release.superseded", "item.obsoleted"],
    )
    .await;
    let proj = project(&c, &admin, &key).await;
    let (item, _v1) = item_with_version(&c, &admin, &proj, "Kinds endpoints panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;

    // Release R1, a new version and release R2, then the item goes obsolete.
    let r1 = release(&c, &ed, &item, "production").await;
    new_version(&c, &admin, &item).await;
    let r2 = release(&c, &ed, &item, "production").await;
    let (s, v) = send(
        &c,
        Method::PATCH,
        &format!("/items/{item}/lifecycle"),
        &ed,
        Some(json!({ "state": "obsolete" })),
    )
    .await;
    assert!(s.is_success(), "obsolete: {s} {v}");

    // D gets two messages for this item, C gets two.
    hook.wait_for(&d_name, |g| message_item(g) == item, 2, 60)
        .await;
    hook.wait_for(&c_name, |g| message_item(g) == item, 2, 60)
        .await;
    tokio::time::sleep(Duration::from_secs(3)).await;

    // C: only release.published, exactly two for this item (R1 and R2).
    let c_msgs: Vec<Got> = hook
        .all_on(&c_name)
        .into_iter()
        .filter(|g| message_item(g) == item)
        .collect();
    assert_eq!(
        c_msgs.len(),
        2,
        "C gets two messages for this item: {c_msgs:?}"
    );
    assert!(
        c_msgs.iter().all(|g| kind_of(g) == "release.published"),
        "C gets only release.published"
    );
    let c_ids: HashSet<String> = c_msgs
        .iter()
        .map(|g| data(g)["release_id"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(
        c_ids,
        HashSet::from([r1.clone(), r2.clone()]),
        "C gets R1 and R2"
    );

    // D: no release.published, and exactly two for this item (superseded of R1, and obsoleted).
    let d_all = hook.all_on(&d_name);
    assert!(
        d_all.iter().all(|g| kind_of(g) != "release.published"),
        "D gets no release.published"
    );
    let d_msgs: Vec<Got> = d_all
        .into_iter()
        .filter(|g| message_item(g) == item)
        .collect();
    assert_eq!(
        d_msgs.len(),
        2,
        "D gets two messages for this item: {d_msgs:?}"
    );
    let mut d_kinds: Vec<&str> = d_msgs.iter().map(kind_of).collect();
    d_kinds.sort();
    assert_eq!(d_kinds, vec!["item.obsoleted", "release.superseded"]);

    // An endpoint added now gets no old rows.
    let (e_ep, _e_secret) = add_endpoint(&c, &hook, &e_name, &ALL).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(
        hook.all_on(&e_name).iter().all(|g| message_item(g) != item),
        "an endpoint added later gets no message for this item"
    );

    delete_endpoint(&c, &c_ep).await;
    delete_endpoint(&c, &d_ep).await;
    delete_endpoint(&c, &e_ep).await;
    set_gate(&c, false).await;
}

/// A new item in `project` with one version of `bytes` under `filename`: the item id.
async fn drawing_item(
    c: &Client,
    token: &str,
    project: &str,
    description: &str,
    filename: &str,
    bytes: &[u8],
) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": description })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s} {v}");
    let (s, blob) = upload(c, token, bytes.to_vec()).await;
    assert!(s.is_success(), "upload: {s} {blob}");
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({ "sha256": blob["blob"]["sha256"], "filename": filename })),
    )
    .await;
    assert!(s.is_success(), "checkin {filename}: {s} {v}");
    let _ = send(
        c,
        Method::DELETE,
        &format!("/items/{item}/checkout"),
        token,
        None,
    )
    .await;
    item
}

// ── 3b. A release with drawing PDFs sends release.drawings ──────────────────

#[tokio::test]
#[ignore]
async fn e2e_messages_release_drawings_after_the_pdf_job() {
    let _settings = ORG_SETTINGS.lock().await;
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/release-drawing-pdf",
        &admin,
        Some(json!({ "release_drawing_pdf": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "setting on: {v}");

    let hook = start_hook().await;
    let name = format!("drw-{key}");
    let (ep, secret) = add_endpoint(&c, &hook, &name, &["release.drawings"]).await;

    let proj = project(&c, &admin, &key).await;
    let bytes = br#"{"format":"solidcraft-drawing/30","id":"d1","name":"MsgDwg","sources":[]}"#;
    let item = drawing_item(&c, &admin, &proj, "Message drawing", "msg.scdwg", bytes).await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;
    let rev = release(&c, &ed, &item, "production").await;

    let msgs = hook
        .wait_for(
            &name,
            |g| kind_of(g) == "release.drawings" && data(g)["release"]["id"] == json!(rev),
            1,
            60,
        )
        .await;
    assert_eq!(msgs.len(), 1, "one release.drawings message: {msgs:?}");
    let msg = &msgs[0];
    check_signature(&secret, msg);
    let d = data(msg);
    assert_eq!(d["state"], json!("ready"), "the message state: {d}");
    let drawings = d["drawings"].as_array().expect("the drawings list");
    assert_eq!(drawings.len(), 1, "one drawing: {d}");
    assert_eq!(drawings[0]["name"], json!("MsgDwg"), "the drawing name: {d}");
    assert_eq!(d["release"]["id"], json!(rev), "the release is the revision: {d}");
    assert_eq!(
        d["release"]["drawings"]["state"],
        json!("ready"),
        "the release drawings state: {d}"
    );
    assert!(d["job_id"].is_string(), "the message names its job: {d}");
    // The message's own state agrees with the server's record of the release.
    let (s, v) = send(&c, Method::GET, &format!("/releases/{rev}/drawings"), &admin, None).await;
    assert_eq!(s, StatusCode::OK, "read the release PDFs: {v}");
    assert_eq!(v["state"], json!("ready"), "the release PDFs state: {v}");
    assert_eq!(v["drawings"].as_array().map(Vec::len), Some(1), "{v}");

    delete_endpoint(&c, &ep).await;
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/release-drawing-pdf",
        &admin,
        Some(json!({ "release_drawing_pdf": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "setting off: {v}");
    set_gate(&c, false).await;
}

// ── 4. The admin routes ────────────────────────────────────────────────────

#[tokio::test]
#[ignore]
async fn e2e_message_routes_need_an_org_admin() {
    let _settings = ORG_SETTINGS.lock().await;
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let fake = Uuid::new_v4().to_string();
    let fake_delivery = Uuid::new_v4().to_string();
    let ep = format!("/release-messages/endpoints/{fake}");
    let retry = format!("/release-messages/deliveries/{fake_delivery}/retry");

    // The eight routes, with a fake id where a path has one.
    let routes: Vec<(Method, String, Option<Value>)> = vec![
        (Method::GET, "/release-messages/endpoints".into(), None),
        (
            Method::POST,
            "/release-messages/endpoints".into(),
            Some(json!({ "url": "https://hooks.example.com/x", "kinds": ["release.published"] })),
        ),
        (Method::PATCH, ep.clone(), Some(json!({ "enabled": false }))),
        (Method::DELETE, ep.clone(), None),
        (Method::POST, format!("{ep}/secret"), None),
        (Method::POST, format!("{ep}/test"), None),
        (Method::GET, "/release-messages/deliveries".into(), None),
        (Method::POST, retry.clone(), None),
    ];

    // A service account and the other roles get 403 on each route.
    let (_account, svc) = service_account(&c, &key).await;
    let (_, editor) = user_with_role(&c, &key, "editor").await;
    let (_, operator) = user_with_role(&c, &key, "operator").await;
    let (_, viewer) = user_with_role(&c, &key, "viewer").await;
    for (who, token) in [
        ("a service account", &svc),
        ("an editor", &editor),
        ("an operator", &operator),
        ("a viewer", &viewer),
    ] {
        for (m, path, body) in &routes {
            let (s, v) = send(&c, m.clone(), path, token, body.clone()).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{who}: {m} {path}: {s} {v}");
        }
    }

    // The admin gets 404 for unknown ids.
    let unknown: Vec<(Method, String, Option<Value>)> = vec![
        (Method::PATCH, ep.clone(), Some(json!({ "enabled": false }))),
        (Method::DELETE, ep.clone(), None),
        (Method::POST, format!("{ep}/secret"), None),
        (Method::POST, format!("{ep}/test"), None),
        (Method::POST, retry.clone(), None),
        (
            Method::GET,
            format!("/release-messages/deliveries?endpoint_id={fake}"),
            None,
        ),
    ];
    for (m, path, body) in &unknown {
        let (s, v) = send(&c, m.clone(), path, &admin, body.clone()).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "unknown id: {m} {path}: {s} {v}");
    }

    // Bad input gets 400.
    let bad: Vec<(Method, String, Option<Value>)> = vec![
        (
            Method::POST,
            "/release-messages/endpoints".into(),
            Some(json!({ "url": "ftp://x.example.com/a", "kinds": ["release.published"] })),
        ),
        (
            Method::POST,
            "/release-messages/endpoints".into(),
            Some(
                json!({ "url": "http://user:pw@x.example.com/a", "kinds": ["release.published"] }),
            ),
        ),
        (
            Method::POST,
            "/release-messages/endpoints".into(),
            Some(json!({ "url": "https://x.example.com/a", "kinds": [] })),
        ),
        (
            Method::POST,
            "/release-messages/endpoints".into(),
            Some(json!({ "url": "https://x.example.com/a", "kinds": ["release.created"] })),
        ),
        (
            Method::GET,
            "/release-messages/deliveries?status=lost".into(),
            None,
        ),
    ];
    for (m, path, body) in &bad {
        let (s, v) = send(&c, m.clone(), path, &admin, body.clone()).await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "bad input: {m} {path} {body:?}: {s} {v}"
        );
    }

    // The capabilities route is public and lists the feature.
    let r = c
        .get(format!("{}/capabilities", base()))
        .send()
        .await
        .expect("request");
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "GET /capabilities without a token"
    );
    let caps: Value = r.json().await.expect("json body");
    assert!(
        caps["features"]
            .as_array()
            .expect("features is an array")
            .iter()
            .any(|f| f.as_str() == Some("release_messages")),
        "features: {caps}"
    );

    // The admin makes endpoint F. The audit trail names it, and never holds its secret.
    let (s, v) = send(
        &c,
        Method::POST,
        "/release-messages/endpoints",
        &admin,
        Some(json!({
            "url": format!("https://hooks.example.com/f-{key}"),
            "kinds": ["release.published"],
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "create F: {s} {v}");
    let f = v["endpoint"]["id"].as_str().expect("F id").to_string();
    let f_secret = v["secret"].as_str().expect("F secret").to_string();

    // A PATCH with nothing to change is refused.
    let (s, v) = send(
        &c,
        Method::PATCH,
        &format!("/release-messages/endpoints/{f}"),
        &admin,
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "an empty PATCH: {s} {v}");

    let events = audit_events(&c, &admin).await;
    let created = events
        .iter()
        .find(|e| e["action"] == json!("release_endpoint.created") && e["object_id"] == json!(f))
        .unwrap_or_else(|| panic!("no release_endpoint.created event for F"));
    assert!(
        !created.to_string().contains(&f_secret),
        "the audit event holds no secret: {created}"
    );

    // Another organization: it does not list F, and it cannot reach F or G.
    if let Some(other) = other_org_token() {
        let (s, v) = send(
            &c,
            Method::POST,
            "/release-messages/endpoints",
            &admin,
            Some(json!({
                "url": format!("https://hooks.example.com/g-{key}"),
                "kinds": ["release.published"],
            })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "create G: {s} {v}");
        let g = v["endpoint"]["id"].as_str().expect("G id").to_string();

        let (s, v) = send(&c, Method::GET, "/release-messages/endpoints", &other, None).await;
        assert_eq!(s, StatusCode::OK, "the other organization lists: {s} {v}");
        let listed: Vec<&str> = v["endpoints"]
            .as_array()
            .map(|a| a.iter().filter_map(|e| e["id"].as_str()).collect())
            .unwrap_or_default();
        assert!(
            !listed.contains(&f.as_str()),
            "F is not in the other organization's list"
        );
        assert!(
            !listed.contains(&g.as_str()),
            "G is not in the other organization's list"
        );

        let other_g = format!("/release-messages/endpoints/{g}");
        let (s, v) = send(
            &c,
            Method::PATCH,
            &other_g,
            &other,
            Some(json!({ "enabled": false })),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "PATCH G by the other organization: {s} {v}"
        );
        let (s, v) = send(&c, Method::DELETE, &other_g, &other, None).await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "DELETE G by the other organization: {s} {v}"
        );
        let (s, v) = send(&c, Method::POST, &format!("{other_g}/test"), &other, None).await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "test G by the other organization: {s} {v}"
        );

        delete_endpoint(&c, &g).await;
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the cross-organization checks are left out");
    }

    // Delete F: the audit trail names the deletion too.
    delete_endpoint(&c, &f).await;
    let events = audit_events(&c, &admin).await;
    assert!(
        events
            .iter()
            .any(|e| e["action"] == json!("release_endpoint.deleted") && e["object_id"] == json!(f)),
        "no release_endpoint.deleted event for F"
    );

    set_gate(&c, false).await;
}
