//! End-to-end test of the Fleet Manager: real HTTP server, a fake node over a
//! real WebSocket, and OpenAI API requests through the full dispatch path.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::auth::AuthConfig;
use crate::catalog::Catalog;
use crate::db::Db;
use crate::state::AppState;

const API_KEY: &str = "test-client-key";
const ADMIN: &str = "test-admin-token";

const CATALOG: &str = r#"
[[model]]
alias = "m1"
display_name = "Model One"

[[model.variant]]
vendor = "nvidia"
backend = "llama.cpp"
download_url = "https://example.com/m1.gguf"
sha256 = "abababababababababababababababababababababababababababababababab"
size_bytes = 10
context_length = 4096
params_billions = 7.0
"#;

struct Server {
    base: String,
    ws: String,
    _db_dir: TempDir,
}

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn start_server() -> Server {
    let dir = std::env::temp_dir().join(format!("jw-fm-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::connect(dir.join("fleet.db").to_str().unwrap())
        .await
        .unwrap();
    let auth = AuthConfig::new(
        &[API_KEY.to_string()],
        Some(ADMIN),
        Some(axum::http::HeaderName::from_static("x-node-cn")),
    );
    let state = AppState::new(Catalog::from_toml(CATALOG).unwrap(), db, auth);
    let app = crate::build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        base: format!("http://{addr}"),
        ws: format!("ws://{addr}/node/connect"),
        _db_dir: TempDir(dir),
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_node(server: &Server, cn: Option<&str>) -> Result<Ws, String> {
    let mut req = server.ws.as_str().into_client_request().unwrap();
    if let Some(cn) = cn {
        req.headers_mut().insert("x-node-cn", cn.parse().unwrap());
    }
    tokio_tungstenite::connect_async(req)
        .await
        .map(|(ws, _)| ws)
        .map_err(|e| e.to_string())
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(WsMessage::Text(v.to_string().into()))
        .await
        .unwrap();
}

async fn recv(ws: &mut Ws) -> Option<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(t)))) => return Some(serde_json::from_str(&t).unwrap()),
            Ok(Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_)))) => continue,
            _ => return None,
        }
    }
}

fn register(node_id: &str) -> Value {
    json!({ "type": "Register", "payload": {
        "node_id": node_id, "hostname": "h", "os": "linux",
        "gpu": { "vendor": "nvidia", "name": "RTX", "vram_mb": 24000 },
        "limits": { "gpu_power_pct": 100, "memory_limit_mb": 24000 },
        "selected_models": ["m1"]
    }})
}

/// Bring a node online with m1 ready, then answer every dispatch with
/// "Hel" + "lo" and a Done carrying usage.
async fn run_fake_node(mut ws: Ws, node_id: &'static str) {
    send(&mut ws, register(node_id)).await;
    send(&mut ws, json!({ "type": "CatalogRequest" })).await;
    let cat = recv(&mut ws).await.expect("catalog response");
    assert_eq!(cat["type"], "CatalogResponse");
    assert_eq!(cat["payload"]["models"][0]["id"], "m1");

    send(
        &mut ws,
        json!({ "type": "ModelStatus", "payload": { "node_id": node_id, "ready_models": ["m1"] }}),
    )
    .await;
    send(&mut ws, json!({ "type": "Heartbeat", "payload": { "node_id": node_id, "schedule_state": "awake",
        "metrics": { "vram_used_mb": 1000, "vram_total_mb": 24000, "gpu_util_pct": 10.0, "tps": 50.0, "latency_ms": 20.0, "in_flight": 0 }}})).await;

    tokio::spawn(async move {
        while let Some(Ok(frame)) = ws.next().await {
            let WsMessage::Text(t) = frame else { continue };
            let msg: Value = serde_json::from_str(&t).unwrap();
            if msg["type"] != "PromptDispatch" {
                continue;
            }
            let rid = msg["payload"]["request_id"].as_str().unwrap().to_string();
            for (i, d) in ["Hel", "lo"].iter().enumerate() {
                send(&mut ws, json!({ "type": "TokenChunk", "payload": { "request_id": rid, "delta": d, "index": i }})).await;
            }
            send(
                &mut ws,
                json!({ "type": "Done", "payload": { "request_id": rid,
                "usage": { "prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5 }, "finish_reason": "length" }}),
            )
            .await;
        }
    });
}

async fn wait_for<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..50 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn models(http: &reqwest::Client, base: &str) -> Vec<String> {
    let v: Value = http
        .get(format!("{base}/v1/models"))
        .bearer_auth(API_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_request_path_with_auth() {
    let server = start_server().await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = server.base.clone();

    // --- Client API auth ---------------------------------------------------
    let r = http.get(format!("{base}/v1/models")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = http
        .get(format!("{base}/v1/models"))
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert!(models(&http, &base).await.is_empty());
    assert_eq!(
        http.get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // --- Node identity ----------------------------------------------------
    assert!(
        connect_node(&server, None).await.is_err(),
        "tunnel without verified identity must be refused"
    );

    // A node may not register under another certificate's identity.
    let mut impostor = connect_node(&server, Some("node-b")).await.unwrap();
    send(&mut impostor, register("node-a")).await;
    assert!(
        recv(&mut impostor).await.is_none(),
        "impostor tunnel should close"
    );

    // --- Node comes online -------------------------------------------------
    let ws = connect_node(&server, Some("node-a")).await.unwrap();
    run_fake_node(ws, "node-a").await;
    wait_for("m1 to be listed", || async {
        models(&http, &base).await == vec!["m1".to_string()]
    })
    .await;

    // Another node cannot change node-a's state by naming it in a message.
    let mut other = connect_node(&server, Some("node-b")).await.unwrap();
    send(&mut other, register("node-b")).await;
    send(
        &mut other,
        json!({ "type": "ModelStatus", "payload": { "node_id": "node-a", "ready_models": [] }}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(models(&http, &base).await, vec!["m1".to_string()]);

    // --- Streaming completion ---------------------------------------------
    let body = http
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(API_KEY)
        .json(&json!({ "model": "m1", "stream": true, "messages": [{ "role": "user", "content": "hi" }] }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let deltas: String = body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .map(String::from)
        })
        .collect();
    assert_eq!(deltas, "Hello");
    assert!(body.contains("data: [DONE]"));

    // --- Buffered completion ----------------------------------------------
    let v: Value = http
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(API_KEY)
        .json(&json!({ "model": "m1", "messages": [{ "role": "user", "content": "hi" }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello");
    assert_eq!(v["usage"]["total_tokens"], 5);
    assert_eq!(v["choices"][0]["finish_reason"], "length");

    // Unknown model -> 503.
    let r = http
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(API_KEY)
        .json(&json!({ "model": "nope", "messages": [] }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 503);

    // --- Admin API and earnings -------------------------------------------
    let r = http
        .get(format!("{base}/admin/nodes"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = http
        .get(format!("{base}/admin/nodes"))
        .bearer_auth(API_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401, "client key must not grant admin access");

    wait_for("two delivery ledger entries", || async {
        let v: Value = http
            .get(format!("{base}/admin/nodes/node-a"))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        v["entries"]
            .as_array()
            .map(|e| e.iter().filter(|x| x["kind"] == "delivery").count() == 2)
            .unwrap_or(false)
    })
    .await;

    let nodes: Value = http
        .get(format!("{base}/admin/nodes"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = nodes
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["node_id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"node-a"));
    assert!(!ids.iter().any(|id| *id == "node-a" && ids.len() > 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_disconnect_fails_in_flight_request() {
    let server = start_server().await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = server.base.clone();

    let mut ws = connect_node(&server, Some("node-x")).await.unwrap();
    send(&mut ws, register("node-x")).await;
    send(
        &mut ws,
        json!({ "type": "ModelStatus", "payload": { "node_id": "node-x", "ready_models": ["m1"] }}),
    )
    .await;
    send(&mut ws, json!({ "type": "Heartbeat", "payload": { "node_id": "node-x", "schedule_state": "awake",
        "metrics": { "vram_used_mb": 0, "vram_total_mb": 24000, "gpu_util_pct": 0.0, "tps": 0.0, "latency_ms": 0.0, "in_flight": 0 }}})).await;
    wait_for("m1 to be listed", || async {
        models(&http, &base).await == vec!["m1".to_string()]
    })
    .await;

    // The node takes the request, then drops off the network.
    tokio::spawn(async move {
        while let Some(msg) = recv(&mut ws).await {
            if msg["type"] == "PromptDispatch" {
                break;
            }
        }
        drop(ws);
    });

    let r = tokio::time::timeout(
        Duration::from_secs(10),
        http.post(format!("{base}/v1/chat/completions"))
            .bearer_auth(API_KEY)
            .json(&json!({ "model": "m1", "messages": [{ "role": "user", "content": "hi" }] }))
            .send(),
    )
    .await
    .expect("request must not hang when the node disconnects")
    .unwrap();
    assert_eq!(r.status(), 502);
    assert!(models(&http, &base).await.is_empty());
}
