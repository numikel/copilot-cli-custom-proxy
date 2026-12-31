use axum::{
    body::{Body, Bytes},
    http::HeaderMap,
    response::Response,
    routing::{any, get, post},
    Json, Router,
};
use proxy_core::{build_router, classify_model, AppState, ModelKind, RuntimeConfig};
use serde_json::json;
use std::sync::Arc;

/// Runs the given router on a random port and returns its base URL.
async fn spawn(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

/// Upstream stub: echoes back what it saw (model, headers, query).
async fn echo(headers: HeaderMap, uri: axum::http::Uri, body: Bytes) -> Json<serde_json::Value> {
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    Json(json!({
        "model": parsed.get("model"),
        "authorization": headers.get("authorization").and_then(|v| v.to_str().ok()),
        "x_api_key": headers.get("x-api-key").and_then(|v| v.to_str().ok()),
        "x_test": headers.get("x-test").and_then(|v| v.to_str().ok()),
        "host": headers.get("host").and_then(|v| v.to_str().ok()),
        "query": uri.query(),
    }))
}

/// A runtime config whose endpoint points at the given upstream's
/// `/chat/completions` (so the derived base is exactly `upstream`).
fn config_for(upstream: &str) -> RuntimeConfig {
    RuntimeConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        endpoint_url: format!("{upstream}/chat/completions"),
        ..RuntimeConfig::default()
    }
}

/// A runtime config used by the model-fetch tests (base derived from the chat
/// endpoint, so `/models` resolves to `{upstream}/models`).
fn fetch_config_for(upstream: &str) -> RuntimeConfig {
    RuntimeConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        endpoint_url: format!("{upstream}/chat/completions"),
        ..RuntimeConfig::default()
    }
}

#[tokio::test]
async fn replaces_model_and_injects_auth() {
    let upstream = spawn(Router::new().route("/chat/completions", post(echo))).await;

    let state = Arc::new(AppState::new(config_for(&upstream)));
    state.set_models(vec![classify_model("model-a"), classify_model("model-b")]);
    state.set_api_key("test-key");
    assert!(state.set_selected_model("model-b"));

    let proxy = spawn(build_router(state)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{proxy}/chat/completions"))
        .header("x-test", "hello")
        .json(&json!({ "model": "original", "messages": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();

    // model replaced with the one selected in the tray
    assert_eq!(v["model"], "model-b");
    // Authorization overridden with the in-memory key
    assert_eq!(v["authorization"], "Bearer test-key");
    // original (non-filtered) headers are forwarded
    assert_eq!(v["x_test"], "hello");
    // Host points at the upstream, not the proxy (original Host not sent)
    let upstream_authority = upstream.trim_start_matches("http://");
    assert_eq!(v["host"], upstream_authority);
}

#[tokio::test]
async fn missing_api_key_returns_502() {
    let upstream = spawn(Router::new().route("/chat/completions", post(echo))).await;

    // API key intentionally not set
    let state = Arc::new(AppState::new(config_for(&upstream)));
    let proxy = spawn(build_router(state)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{proxy}/chat/completions"))
        .json(&json!({ "model": "original", "messages": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 502);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["type"], "proxy_error");
}

#[tokio::test]
async fn forwards_non_json_body_unchanged() {
    async fn echo_raw(body: Bytes) -> Vec<u8> {
        body.to_vec()
    }
    let upstream = spawn(Router::new().fallback(any(echo_raw))).await;

    let state = Arc::new(AppState::new(config_for(&upstream)));
    state.set_api_key("k");
    let proxy = spawn(build_router(state)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{proxy}/anything"))
        .body("not-json-payload")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "not-json-payload");
}

#[tokio::test]
async fn fetches_models_from_endpoint() {
    async fn models() -> Json<serde_json::Value> {
        Json(json!({ "object": "list", "data": [{ "id": "alpha" }, { "id": "beta" }] }))
    }
    let upstream = spawn(Router::new().route("/models", get(models))).await;

    let state = AppState::new(fetch_config_for(&upstream));
    state.set_api_key("k");

    let fetched = proxy_core::fetch_models(&state).await.unwrap();
    assert_eq!(fetched.len(), 2);
    assert_eq!(fetched[0].id, "alpha");
    assert!(fetched[0].chat);
    assert_eq!(fetched[1].id, "beta");
    assert!(fetched[1].chat);

    // set_models adopts the first model as the selection when none is set.
    state.set_models(fetched);
    assert_eq!(state.selected_model(), "alpha");
    assert!(state.set_selected_model("beta"));
    assert!(!state.set_selected_model("unknown"));
}

#[tokio::test]
async fn fetch_models_requires_api_key() {
    let upstream = spawn(Router::new()).await;
    let state = AppState::new(fetch_config_for(&upstream));

    let err = proxy_core::fetch_models(&state).await.unwrap_err();
    assert!(err.contains("API key"));
}

#[tokio::test]
async fn fetch_models_classifies_mixed_kinds() {
    // Upstream returns a mix: one chat model, one embedding model, one audio model.
    async fn models_mixed() -> Json<serde_json::Value> {
        Json(json!({
            "object": "list",
            "data": [
                { "id": "gpt-4o" },
                { "id": "text-embedding-3-large" },
                { "id": "whisper-1" },
            ]
        }))
    }
    let upstream = spawn(Router::new().route("/models", get(models_mixed))).await;

    let state = AppState::new(fetch_config_for(&upstream));
    state.set_api_key("k");

    let fetched = proxy_core::fetch_models(&state).await.unwrap();
    assert_eq!(fetched.len(), 3);

    // gpt-4o → chat model
    let gpt = fetched.iter().find(|m| m.id == "gpt-4o").unwrap();
    assert!(gpt.chat, "gpt-4o should be a chat model");
    assert_eq!(gpt.kind, None);

    // text-embedding-3-large → embed (non-chat)
    let emb = fetched
        .iter()
        .find(|m| m.id == "text-embedding-3-large")
        .unwrap();
    assert!(
        !emb.chat,
        "text-embedding-3-large should not be a chat model"
    );
    assert_eq!(emb.kind, Some(ModelKind::Embed));

    // whisper-1 → audio (non-chat)
    let aud = fetched.iter().find(|m| m.id == "whisper-1").unwrap();
    assert!(!aud.chat, "whisper-1 should not be a chat model");
    assert_eq!(aud.kind, Some(ModelKind::Audio));

    // Confirm helper: only gpt-4o in chat_model_ids after set_models.
    state.set_models(fetched);
    let chat_ids = state.chat_model_ids();
    assert_eq!(chat_ids, vec!["gpt-4o".to_string()]);
}

#[tokio::test]
async fn forwards_to_base_derived_from_responses_endpoint() {
    // Endpoint ends in /responses → base is the upstream root, and a request to
    // the proxy's /responses path forwards to {upstream}/responses.
    let upstream = spawn(Router::new().route("/responses", post(echo))).await;

    let config = RuntimeConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        endpoint_url: format!("{upstream}/responses"),
        ..RuntimeConfig::default()
    };
    let state = Arc::new(AppState::new(config));
    state.set_models(vec![classify_model("model-a")]);
    state.set_api_key("k");
    let proxy = spawn(build_router(state)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{proxy}/responses"))
        .json(&json!({ "model": "original", "input": "hi" }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["model"], "model-a");
    assert_eq!(v["authorization"], "Bearer k");
}

#[tokio::test]
async fn unconfigured_endpoint_returns_502() {
    let state = Arc::new(AppState::new(RuntimeConfig::default()));
    state.set_api_key("k");
    let proxy = spawn(build_router(state)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{proxy}/chat/completions"))
        .json(&json!({ "model": "x", "messages": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 502);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["type"], "proxy_error");
}

#[tokio::test]
async fn reconfigures_endpoint_and_forwards_to_new_upstream() {
    // Two independent upstreams; the echo reports the Host it saw, so we can tell
    // which one a request actually reached.
    let upstream_a = spawn(Router::new().route("/chat/completions", post(echo))).await;
    let upstream_b = spawn(Router::new().route("/chat/completions", post(echo))).await;

    let state = Arc::new(AppState::new(config_for(&upstream_a)));
    state.set_models(vec![classify_model("model-a"), classify_model("model-b")]);
    state.set_api_key("k");
    assert!(state.set_selected_model("model-b"));

    let proxy = spawn(build_router(state.clone())).await;
    let client = reqwest::Client::new();

    // Before reconfiguration: request hits upstream A.
    let resp = client
        .post(format!("{proxy}/chat/completions"))
        .json(&json!({ "model": "original", "messages": [] }))
        .send()
        .await
        .unwrap();
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["host"], upstream_a.trim_start_matches("http://"));
    assert_eq!(v["model"], "model-b");

    // Live swap to upstream B; model-b is still in the new catalog → selection
    // is preserved (never reset to an empty model).
    state.swap_endpoint(
        format!("{upstream_b}/chat/completions"),
        vec![classify_model("model-b"), classify_model("model-c")],
    );
    assert_eq!(state.selected_model(), "model-b");

    // After reconfiguration: the same proxy now forwards to upstream B.
    let resp = client
        .post(format!("{proxy}/chat/completions"))
        .json(&json!({ "model": "original", "messages": [] }))
        .send()
        .await
        .unwrap();
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["host"], upstream_b.trim_start_matches("http://"));
    assert_eq!(v["model"], "model-b");
    // Crucially, never an empty model string mid-swap.
    assert_ne!(v["model"], "");
}

#[tokio::test]
async fn serve_with_lets_loopback_through_without_a_token() {
    // The production serve path adds gateway auth + ConnectInfo. A loopback
    // client must still pass even when exposure + a token are configured.
    let upstream = spawn(Router::new().route("/chat/completions", post(echo))).await;

    let mut config = config_for(&upstream);
    config.expose_to_network = true;
    config.proxy_token = Some("super-secret".to_string());
    let state = Arc::new(AppState::new(config));
    state.set_models(vec![classify_model("model-a")]);
    state.set_api_key("k");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        proxy_core::serve_with(listener, state, std::future::pending())
            .await
            .unwrap();
    });
    let proxy = format!("http://{addr}");

    let client = reqwest::Client::new();
    // No Authorization header at all — loopback is exempt from the token.
    let resp = client
        .post(format!("{proxy}/chat/completions"))
        .json(&json!({ "model": "original", "messages": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["model"], "model-a");
    // The upstream still receives the injected key, not the gateway token.
    assert_eq!(v["authorization"], "Bearer k");
}

#[tokio::test]
async fn streams_response_through() {
    async fn stream_sse() -> Response {
        let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(Bytes::from("data: chunk-1\n\n")),
            Ok(Bytes::from("data: chunk-2\n\n")),
            Ok(Bytes::from("data: [DONE]\n\n")),
        ];
        let stream = futures_util::stream::iter(chunks);
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream))
            .unwrap()
    }

    let upstream = spawn(Router::new().route("/chat/completions", post(stream_sse))).await;

    let state = Arc::new(AppState::new(config_for(&upstream)));
    state.set_api_key("k");
    let proxy = spawn(build_router(state)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{proxy}/chat/completions"))
        .json(&json!({ "model": "x", "messages": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let text = resp.text().await.unwrap();
    assert_eq!(text, "data: chunk-1\n\ndata: chunk-2\n\ndata: [DONE]\n\n");
}

#[tokio::test]
async fn messages_maps_proxy_cc_label_and_strips_v1() {
    use proxy_core::CcSlot;

    // Upstream exposes /v1/messages (Claude Code targets /v1/messages; the proxy
    // strips the duplicate /v1 because the base already ends in /v1).
    let upstream = spawn(Router::new().route("/v1/messages", post(echo))).await;

    let config = RuntimeConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        endpoint_url: format!("{upstream}/v1/messages"),
        ..RuntimeConfig::default()
    };
    let state = Arc::new(AppState::new(config));
    state.set_models(vec![classify_model("vendor/opus-x")]);
    state.set_api_key("k");
    state
        .set_cc_slot(CcSlot::Opus, Some("vendor/opus-x".into()), false)
        .unwrap();

    let proxy = spawn(build_router(state)).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{proxy}/v1/messages"))
        .header("x-api-key", "client-secret")
        .json(&json!({ "model": "proxy-cc/opus", "messages": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    // Label mapped to the configured catalog id.
    assert_eq!(v["model"], "vendor/opus-x");
    // Upstream auth is the injected key, not the client's x-api-key.
    assert_eq!(v["authorization"], "Bearer k");
    assert!(
        v["x_api_key"].is_null(),
        "client x-api-key must be stripped before forwarding"
    );
    assert_eq!(v["host"], upstream.trim_start_matches("http://"));
}

#[tokio::test]
async fn messages_unconfigured_slot_returns_502() {
    let upstream = spawn(Router::new().route("/v1/messages", post(echo))).await;
    let config = RuntimeConfig {
        listen_addr: "127.0.0.1:0".to_string(),
        endpoint_url: format!("{upstream}/v1/messages"),
        ..RuntimeConfig::default()
    };
    let state = Arc::new(AppState::new(config));
    state.set_api_key("k");

    let proxy = spawn(build_router(state)).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{proxy}/v1/messages"))
        .json(&json!({ "model": "proxy-cc/opus", "messages": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 502);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["type"], "proxy_error");
    assert!(v["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Opus slot not configured"));
}

#[tokio::test]
async fn forwards_query_string_and_upstream_status_and_records_log() {
    async fn custom_status(uri: axum::http::Uri) -> Response {
        Response::builder()
            .status(429)
            .header("x-upstream-id", "req-42")
            .header("connection", "keep-alive")
            .body(Body::from(uri.query().unwrap_or("").to_string()))
            .unwrap()
    }

    let upstream = spawn(Router::new().route("/chat/completions", post(custom_status))).await;
    let state = Arc::new(AppState::new(config_for(&upstream)));
    state.set_models(vec![classify_model("model-a")]);
    state.set_api_key("k");

    let proxy = spawn(build_router(state.clone())).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{proxy}/chat/completions?api-version=2026-01"))
        .json(&json!({ "model": "orig", "messages": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 429);
    assert_eq!(resp.headers().get("x-upstream-id").unwrap(), "req-42");
    assert_eq!(resp.text().await.unwrap(), "api-version=2026-01");

    let log = state.request_log();
    assert_eq!(log.count, 1);
    assert_eq!(log.last_model, "model-a");
    assert_eq!(log.last_path, "/chat/completions?api-version=2026-01");
    assert_eq!(
        log.last_target,
        format!("{upstream}/chat/completions?api-version=2026-01")
    );
    assert_eq!(log.last_status, Some(429));
}

#[tokio::test]
async fn fetch_models_extracts_token_limits_and_handles_errors() {
    async fn models_ok() -> Json<serde_json::Value> {
        Json(json!({
            "object": "list",
            "data": [{
                "id": "gpt-4o",
                "context_length": 128000,
                "top_provider": { "max_completion_tokens": 16384 }
            }]
        }))
    }
    async fn models_unauth() -> axum::http::StatusCode {
        axum::http::StatusCode::UNAUTHORIZED
    }
    async fn models_bad_json() -> &'static str {
        "{not-json"
    }
    async fn models_empty() -> Json<serde_json::Value> {
        Json(json!({ "object": "list", "data": [] }))
    }

    let ok_up = spawn(Router::new().route("/models", get(models_ok))).await;
    let state = AppState::new(fetch_config_for(&ok_up));
    state.set_api_key("k");
    let fetched = proxy_core::fetch_models(&state).await.unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].max_prompt_tokens, Some(128_000));
    assert_eq!(fetched[0].max_output_tokens, Some(16_384));

    let unauth_up = spawn(Router::new().route("/models", get(models_unauth))).await;
    let err = proxy_core::fetch_models_from(
        &state.http,
        &format!("{unauth_up}/chat/completions"),
        &state.api_key().unwrap(),
    )
    .await
    .unwrap_err();
    assert!(err.contains("401"), "expected status in error: {err}");

    let bad_up = spawn(Router::new().route("/models", get(models_bad_json))).await;
    let err = proxy_core::fetch_models_from(
        &state.http,
        &format!("{bad_up}/chat/completions"),
        &state.api_key().unwrap(),
    )
    .await
    .unwrap_err();
    assert!(err.contains("invalid JSON"), "expected JSON error: {err}");

    let empty_up = spawn(Router::new().route("/models", get(models_empty))).await;
    let err = proxy_core::fetch_models_from(
        &state.http,
        &format!("{empty_up}/chat/completions"),
        &state.api_key().unwrap(),
    )
    .await
    .unwrap_err();
    assert!(err.contains("no models"), "expected empty error: {err}");
}

#[tokio::test]
async fn upstream_unreachable_returns_502() {
    // Bind and immediately drop a listener to guarantee an unused local port.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = listener.local_addr().unwrap();
    drop(listener);

    let state = Arc::new(AppState::new(config_for(&format!("http://{dead_addr}"))));
    state.set_models(vec![classify_model("model-a")]);
    state.set_api_key("k");
    let proxy = spawn(build_router(state)).await;

    let resp = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .json(&json!({ "model": "x", "messages": [] }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 502);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["type"], "proxy_error");
}

#[tokio::test]
async fn deeply_nested_json_body_does_not_crash_proxy() {
    // Regression guard (RUSTSEC-2026-0650): untrusted deeply nested JSON must
    // not overflow the stack when `inject_model` parses `serde_json::Value`;
    // hitting serde_json's recursion limit degrades to pass-through cleanly.
    async fn echo_len(body: Bytes) -> String {
        body.len().to_string()
    }
    let upstream = spawn(Router::new().route("/chat/completions", post(echo_len))).await;
    let state = Arc::new(AppState::new(config_for(&upstream)));
    state.set_models(vec![classify_model("model-a")]);
    state.set_api_key("k");
    let proxy = spawn(build_router(state)).await;

    let depth = 512;
    let mut nested = String::with_capacity(depth * 2);
    for _ in 0..depth {
        nested.push('[');
    }
    for _ in 0..depth {
        nested.push(']');
    }

    let resp = reqwest::Client::new()
        .post(format!("{proxy}/chat/completions"))
        .header("content-type", "application/json")
        .body(nested.clone())
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), nested.len().to_string());
}

#[test]
fn raw_value_nesting_bypass_does_not_circumvent_recursion_limit() {
    // Regression test for RUSTSEC-2026-0650: `proxy.rs::inject_model` parses
    // untrusted bodies into `serde_json::Value`. Before serde_json 1.0.157,
    // wrapping 120-deep arrays inside `$serde_json::private::RawValue` bypassed
    // the 128 recursion limit (producing 240-deep nested arrays that stack-overflow
    // at higher layer counts). Patched serde_json must never unwrap this into a
    // >128-deep `Value::Array`.
    let mut nested = "1".to_string();
    for _ in 0..2 {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&nested) {
        assert!(
            !val.is_array(),
            "RUSTSEC-2026-0650: RawValue bypass circumvented serde_json recursion limit"
        );
    }
}

#[tokio::test]
async fn http_client_handles_https_without_crypto_provider_panic() {
    // Characterization guard for reqwest/rustls upgrades: constructing AppState
    // and initiating an HTTPS request must not panic due to a missing rustls
    // CryptoProvider; hitting a closed local port returns a normal Err.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = listener.local_addr().unwrap();
    drop(listener);

    let state = AppState::new(RuntimeConfig::default());
    let result = state
        .http
        .get(format!("https://{dead_addr}/models"))
        .send()
        .await;
    assert!(result.is_err());
}
