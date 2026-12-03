//! Protocol types — node-side mirror of fleet-manager.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleStateValue {
    Awake,
    Asleep,
    Draining,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Apple,
    Intel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OsKind {
    Macos,
    Linux,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    #[serde(rename = "vllm")]
    Vllm,
    #[serde(rename = "llama.cpp")]
    LlamaCpp,
    #[serde(rename = "mlx")]
    Mlx,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuInfo {
    pub vendor: GpuVendor,
    pub name: String,
    pub vram_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnerLimits {
    pub gpu_power_pct: u8,
    pub memory_limit_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metrics {
    pub vram_used_mb: u64,
    pub vram_total_mb: u64,
    pub gpu_util_pct: f64,
    pub tps: f64,
    pub latency_ms: f64,
    pub in_flight: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    pub display_name: String,
    pub download_url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub context_length: u32,
    pub params_billions: f64,
    pub backend: Backend,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Register {
    pub node_id: String,
    pub hostname: String,
    pub os: OsKind,
    pub gpu: GpuInfo,
    pub limits: OwnerLimits,
    pub selected_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogResponse {
    pub models: Vec<CatalogModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Heartbeat {
    pub node_id: String,
    pub metrics: Metrics,
    pub schedule_state: ScheduleStateValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelStatus {
    pub node_id: String,
    pub ready_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleState {
    pub node_id: String,
    pub state: ScheduleStateValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptDispatch {
    pub request_id: String,
    pub model: String,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenChunk {
    pub request_id: String,
    pub delta: String,
    pub index: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Done {
    pub request_id: String,
    pub usage: Usage,
    /// `stop` (end of turn or stop sequence) or `length` (token limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtoError {
    pub request_id: String,
    pub message: String,
}

/// A tunnel message envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum Message {
    /// Node -> Fleet Manager
    Register(Register),
    CatalogRequest,
    Heartbeat(Heartbeat),
    ModelStatus(ModelStatus),
    ScheduleState(ScheduleState),
    TokenChunk(TokenChunk),
    Done(Done),
    Error(ProtoError),
    /// Fleet Manager -> Node
    CatalogResponse(CatalogResponse),
    PromptDispatch(PromptDispatch),
}

impl Message {
    /// Serialize to a JSON string for the wire.
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
    /// Parse a JSON string from the wire.
    pub fn from_json(s: &str) -> serde_json::Result<Self> {
        serde_json::from_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_request_has_no_payload() {
        let json = Message::CatalogRequest.to_json().unwrap();
        assert_eq!(json, r#"{"type":"CatalogRequest"}"#);
        assert!(matches!(
            Message::from_json(&json).unwrap(),
            Message::CatalogRequest
        ));
    }

    #[test]
    fn register_wire_shape() {
        let msg = Message::Register(Register {
            node_id: "n1".into(),
            hostname: "box".into(),
            os: OsKind::Linux,
            gpu: GpuInfo {
                vendor: GpuVendor::Nvidia,
                name: "RTX".into(),
                vram_mb: 24000,
            },
            limits: OwnerLimits {
                gpu_power_pct: 80,
                memory_limit_mb: 16000,
            },
            selected_models: vec!["m".into()],
        });
        let v: Value = serde_json::from_str(&msg.to_json().unwrap()).unwrap();
        assert_eq!(v["type"], "Register");
        assert_eq!(v["payload"]["os"], "linux");
        assert_eq!(v["payload"]["gpu"]["vendor"], "nvidia");
        assert_eq!(v["payload"]["limits"]["gpu_power_pct"], 80);
    }

    #[test]
    fn decodes_catalog_response_from_fleet_manager() {
        let wire = json!({
            "type": "CatalogResponse",
            "payload": { "models": [{
                "id": "qwen3-coder",
                "display_name": "Qwen3 Coder",
                "download_url": "https://example.com/q.gguf",
                "sha256": "abc",
                "size_bytes": 10,
                "context_length": 32768,
                "params_billions": 7.6,
                "backend": "llama.cpp"
            }]}
        })
        .to_string();
        match Message::from_json(&wire).unwrap() {
            Message::CatalogResponse(cr) => {
                assert_eq!(cr.models.len(), 1);
                assert_eq!(cr.models[0].backend, Backend::LlamaCpp);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn decodes_prompt_dispatch_with_arbitrary_payload() {
        let wire = json!({
            "type": "PromptDispatch",
            "payload": {
                "request_id": "r1",
                "model": "m",
                "payload": { "messages": [{ "role": "user", "content": "hi" }], "stream": true }
            }
        })
        .to_string();
        match Message::from_json(&wire).unwrap() {
            Message::PromptDispatch(pd) => {
                assert_eq!(pd.request_id, "r1");
                assert_eq!(pd.payload["messages"][0]["content"], "hi");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn schedule_states_are_lowercase() {
        for (st, s) in [
            (ScheduleStateValue::Awake, "awake"),
            (ScheduleStateValue::Asleep, "asleep"),
            (ScheduleStateValue::Draining, "draining"),
        ] {
            assert_eq!(serde_json::to_value(st).unwrap(), json!(s));
        }
    }

    #[test]
    fn rejects_unknown_message_type() {
        assert!(Message::from_json(r#"{"type":"Bogus","payload":{}}"#).is_err());
    }
}
