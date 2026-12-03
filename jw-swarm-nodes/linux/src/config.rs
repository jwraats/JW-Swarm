use serde::{Deserialize, Serialize};
use tracing::info;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "df_f")]
    pub fleet_url: String,
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub node_cert: String,
    #[serde(default)]
    pub ca_cert: String,
    pub limits: Limits,
    #[serde(default)]
    pub schedule: Schedule,
    #[serde(default)]
    pub selected_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Limits {
    #[serde(default = "default_power")]
    pub gpu_power_pct: u8,
    #[serde(default = "default_mem")]
    pub memory_limit_mb: u64,
    /// Model layers to offload to the GPU. Unset offloads all of them;
    /// 0 keeps inference on the CPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_layers: Option<u32>,
    /// Largest context window (tokens) a request may use. Larger windows
    /// need more memory for the KV cache.
    #[serde(default = "default_max_context")]
    pub max_context: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Schedule {
    pub awake_from: String,
    pub awake_until: String,
}

fn df_f() -> String {
    std::env::var("JW_FLEET_URL").unwrap_or_else(|_| "wss://localhost/node/connect".into())
}
fn default_power() -> u8 {
    100
}
fn default_mem() -> u64 {
    24000
}
fn default_max_context() -> u32 {
    8192
}

impl Config {
    /// Load the config file, generating a fresh one on first run.
    ///
    /// A config file that exists but does not parse is an error: silently
    /// regenerating it would overwrite the owner's settings and give the node
    /// a new identity that no longer matches its enrolled certificate.
    pub fn load() -> anyhow::Result<Self> {
        let path = config_path();
        if path.exists() {
            info!("config: {}", path.display());
            let t = std::fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
            Self::parse(&t).map_err(|e| anyhow::anyhow!("invalid config {}: {e}", path.display()))
        } else {
            info!("generating config");
            Ok(Self::generate())
        }
    }

    /// Parse config TOML text.
    pub fn parse(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    pub fn generate() -> Self {
        let nid = uuid::Uuid::new_v4().to_string();
        let hn = std::env::var("HOSTNAME")
            .ok()
            .or_else(|| {
                std::process::Command::new("hostname")
                    .output()
                    .ok()
                    .and_then(|o| String::from_utf8(o.stdout).ok())
            })
            .unwrap_or_else(|| "jw-node".into());
        let nc =
            std::env::var("JW_NODE_CERT").unwrap_or_else(|_| "/etc/jw-swarm-node/node.pem".into());
        let ca = std::env::var("JW_CA_CERT").unwrap_or_else(|_| "/etc/jw-swarm-node/ca.crt".into());
        let s = Self {
            fleet_url: df_f(),
            node_id: nid,
            hostname: hn.trim().into(),
            node_cert: nc,
            ca_cert: ca,
            limits: Limits {
                gpu_power_pct: 100,
                memory_limit_mb: 24000,
                gpu_layers: None,
                max_context: default_max_context(),
            },
            schedule: Schedule {
                awake_from: String::new(),
                awake_until: String::new(),
            },
            selected_models: Vec::new(),
        };
        let p = config_path();
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let txt = "# JW Swarm Node\n#".to_owned() + "\n" + &toml::to_string_pretty(&s).unwrap();
        std::fs::write(&p, txt).ok();
        info!("written {}", p.display());
        s
    }

    pub fn data_dir(&self) -> std::path::PathBuf {
        std::env::var("JW_DATA_DIR")
            .ok()
            .map(std::path::PathBuf::from)
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(|| "/tmp/jw-swarm-node".into())
            .join("jw-swarm-node")
    }

    pub fn model_dir(&self) -> std::path::PathBuf {
        self.data_dir().join("models")
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let p = config_path();
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let txt = "# JW Swarm Node\n#\n".to_owned() + &toml::to_string_pretty(self)?;
        std::fs::write(&p, txt)?;
        Ok(())
    }
}

pub fn config_path() -> std::path::PathBuf {
    std::env::var("JW_CONFIG_DIR")
        .ok()
        .map(std::path::PathBuf::from)
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| "/tmp/jw-swarm-node".into())
        .join("jw-swarm-node/config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_config_with_defaults() {
        let c = Config::parse(
            r#"
            node_id = "n1"
            [limits]
            "#,
        )
        .unwrap();
        assert_eq!(c.node_id, "n1");
        assert_eq!(c.limits.gpu_power_pct, 100);
        assert_eq!(c.limits.memory_limit_mb, 24000);
        assert!(c.selected_models.is_empty());
        assert!(c.schedule.awake_from.is_empty());
    }

    #[test]
    fn parses_full_config() {
        let c = Config::parse(
            r#"
            fleet_url = "wss://fleet.example.com/node/connect"
            node_id = "n2"
            hostname = "box"
            node_cert = "/etc/jw-swarm-node/node.pem"
            ca_cert = "/etc/jw-swarm-node/ca.crt"
            selected_models = ["qwen3-coder"]
            [limits]
            gpu_power_pct = 60
            memory_limit_mb = 8000
            [schedule]
            awake_from = "22:00"
            awake_until = "07:00"
            "#,
        )
        .unwrap();
        assert_eq!(c.fleet_url, "wss://fleet.example.com/node/connect");
        assert_eq!(c.limits.gpu_power_pct, 60);
        assert_eq!(c.selected_models, vec!["qwen3-coder"]);
        assert_eq!(c.schedule.awake_until, "07:00");
    }

    #[test]
    fn rejects_malformed_config() {
        assert!(Config::parse("node_id = ").is_err());
        assert!(
            Config::parse("node_id = \"n\"").is_err(),
            "limits table is required"
        );
    }
}
