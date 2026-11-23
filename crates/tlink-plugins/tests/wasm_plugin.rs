use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};
use tlink_plugin_sdk::HttpRequest;
use tlink_plugins::PluginHost;
use tlink_protocol::LoadResult;
use tlink_sources::{HttpClients, HttpSettings, Sources};

fn build_sample_wasm() -> Vec<u8> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root         = manifest_dir.parent().and_then(|dir| dir.parent()).expect("workspace root");
    let plugin_dir   = root.join("examples").join("sample-plugin");
    let target_dir   = root.join("target").join("plugin-test-build");

    let status = Command::new("cargo")
        .args(["build", "--release", "--target", "wasm32-unknown-unknown", "--target-dir"])
        .arg(&target_dir)
        .current_dir(&plugin_dir)
        .status()
        .expect("failed to invoke cargo for sample plugin");

    assert!(status.success(), "building sample wasm plugin failed");

    let wasm_path = target_dir.join("wasm32-unknown-unknown").join("release").join("tlink_sample_plugin.wasm");
    std::fs::read(&wasm_path).expect("failed to read compiled wasm plugin")
}

#[tokio::test]
async fn loads_wasm_plugin_source_and_http_route() {
    let bytes = build_sample_wasm();
    let http  = HttpClients::new(
        HttpSettings {
            proxy:              None,
            connect_timeout:    Duration::from_secs(5),
            read_timeout:       Duration::from_secs(5),
            buffer_duration_ms: 400,
        },
        None,
    )
    .expect("http clients");

    let mut configs = HashMap::new();
    configs.insert("sample-plugin".to_owned(), json!({ "greeting": "ready-from-config" }));

    let mut host = PluginHost::empty().expect("plugin host");
    host.load_bytes("sample-plugin.wasm", &bytes, &configs, http.clone(), tokio::runtime::Handle::current())
        .expect("load wasm plugin");

    let entries = host.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "sample-plugin");
    assert_eq!(entries[0].version, "0.1.0");

    let mut sources = Sources::new(http, Vec::new());

    for source in host.sources() {
        sources.register(source);
    }

    let loaded = sources.load("sample:demo-track").await;

    match loaded {
        LoadResult::Track(track) => {
            assert_eq!(track.info.title, "demo-track");
            assert_eq!(track.info.source_name, "sample");
            assert!(!track.encoded.is_empty());
        }
        other => panic!("expected track result, got {other:?}"),
    }

    let response = host
        .handle_http(
            "sample-plugin",
            HttpRequest {
                method:  "GET".into(),
                path:    "/ping".into(),
                query:   "a=1".into(),
                headers: Vec::new(),
                body:    Vec::new(),
            },
        )
        .await
        .expect("route matched")
        .expect("http ok");

    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_slice(&response.body).expect("json body");
    assert_eq!(body["ok"], true);
    assert_eq!(body["greeting"], "ready-from-config");
    assert_eq!(body["query"], "a=1");
}
