//! End-to-end check of `GET /capabilities`: a public route that reports the API version and the
//! optional features. The call sends no token. It expects 200, `api` 1, a version string and a
//! `features` list that names `events_stream` and `nc_programs`.
//!
//! Requires a live server:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!
//!   cargo test -p pdm-server --test e2e_capabilities -- --ignored

use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

#[tokio::test]
#[ignore]
async fn e2e_capabilities_is_public_and_lists_features() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let r = c
        .get(format!("{}/capabilities", base()))
        .send()
        .await
        .expect("request");
    assert_eq!(r.status().as_u16(), 200, "GET /capabilities without a token");
    let v: Value = r.json().await.expect("json body");

    assert_eq!(v["api"].as_u64(), Some(1), "api version");
    assert!(
        v["version"].as_str().is_some_and(|s| !s.is_empty()),
        "version is a non-empty string: {v}"
    );
    let features: Vec<&str> = v["features"]
        .as_array()
        .expect("features is an array")
        .iter()
        .map(|f| f.as_str().expect("feature is a string"))
        .collect();
    assert!(features.contains(&"events_stream"), "features: {features:?}");
    assert!(features.contains(&"nc_programs"), "features: {features:?}");
    // Each bundled tool's state (the Settings › System Install switches), so
    // clients can tell what the server offers without admin rights.
    let tools = v["tools"].as_object().expect("tools is an object");
    for name in ["cad-cli", "solidcraft-web", "dutchman", "pdfcraft", "cadcraft"] {
        let t = tools.get(name).unwrap_or_else(|| panic!("tools has {name}: {v}"));
        assert!(t["enabled"].is_boolean(), "{name} enabled: {t}");
        assert!(t["installed"].is_boolean(), "{name} installed: {t}");
    }
}
