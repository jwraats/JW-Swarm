//! GPU discovery and live metrics on Linux.
//!
//! NVIDIA is read through `nvidia-smi`; AMD (amdgpu) and Intel through sysfs
//! under `/sys/class/drm`, so no vendor tools are required for those.

use std::path::{Path, PathBuf};

use crate::proto::{GpuVendor, Metrics};

const DRM: &str = "/sys/class/drm";

/// PCI vendor ids.
const PCI_NVIDIA: &str = "0x10de";
const PCI_AMD: &str = "0x1002";
const PCI_INTEL: &str = "0x8086";

#[derive(Debug, Clone)]
pub struct GpuInfo {
    pub vendor: GpuVendor,
    pub name: String,
    /// Total device memory, if known.
    pub vram_mb: Option<u64>,
}

/// Detect the primary GPU. Discrete NVIDIA/AMD cards win over Intel.
pub fn detect() -> Option<GpuInfo> {
    if let Some(n) = nvidia_query() {
        return Some(GpuInfo {
            vendor: GpuVendor::Nvidia,
            name: n.name,
            vram_mb: Some(n.total_mb),
        });
    }
    let cards = drm_cards(Path::new(DRM));
    for (wanted, vendor, label) in [
        (PCI_NVIDIA, GpuVendor::Nvidia, "NVIDIA GPU"),
        (PCI_AMD, GpuVendor::Amd, "AMD GPU"),
        (PCI_INTEL, GpuVendor::Intel, "Intel GPU"),
    ] {
        if let Some(card) = cards.iter().find(|c| c.vendor == wanted) {
            return Some(GpuInfo {
                vendor,
                name: label.to_string(),
                vram_mb: read_u64(&card.device.join("mem_info_vram_total")).map(|b| b / MB),
            });
        }
    }
    None
}

/// Live GPU metrics; zeros when nothing can be read.
pub fn metrics(vendor: GpuVendor) -> Metrics {
    let mut m = Metrics {
        vram_used_mb: 0,
        vram_total_mb: 0,
        gpu_util_pct: 0.0,
        tps: 0.0,
        latency_ms: 0.0,
        in_flight: 0,
    };
    if vendor == GpuVendor::Nvidia {
        if let Some(n) = nvidia_query() {
            m.vram_used_mb = n.used_mb;
            m.vram_total_mb = n.total_mb;
            m.gpu_util_pct = n.util_pct;
        }
        return m;
    }
    let wanted = match vendor {
        GpuVendor::Amd => PCI_AMD,
        GpuVendor::Intel => PCI_INTEL,
        _ => return m,
    };
    if let Some(card) = drm_cards(Path::new(DRM))
        .into_iter()
        .find(|c| c.vendor == wanted)
    {
        m.vram_total_mb = read_u64(&card.device.join("mem_info_vram_total")).unwrap_or(0) / MB;
        m.vram_used_mb = read_u64(&card.device.join("mem_info_vram_used")).unwrap_or(0) / MB;
        m.gpu_util_pct = read_u64(&card.device.join("gpu_busy_percent")).unwrap_or(0) as f64;
    }
    m
}

const MB: u64 = 1024 * 1024;

struct NvidiaSample {
    name: String,
    used_mb: u64,
    total_mb: u64,
    util_pct: f64,
}

fn nvidia_query() -> Option<NvidiaSample> {
    let o = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,memory.used,memory.total,utilization.gpu",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !o.status.success() {
        return None;
    }
    parse_nvidia_smi(&String::from_utf8_lossy(&o.stdout))
}

/// Parse the first line of `nvidia-smi --query-gpu=name,memory.used,memory.total,utilization.gpu`.
fn parse_nvidia_smi(out: &str) -> Option<NvidiaSample> {
    let line = out.lines().next()?;
    let parts: Vec<&str> = line.split(',').map(str::trim).collect();
    if parts.len() < 4 {
        return None;
    }
    Some(NvidiaSample {
        name: parts[0].to_string(),
        used_mb: parts[1].parse().ok()?,
        total_mb: parts[2].parse().ok()?,
        util_pct: parts[3].parse().unwrap_or(0.0),
    })
}

struct DrmCard {
    vendor: String,
    device: PathBuf,
}

/// `cardN` entries (not connectors like `card0-DP-1`) with their PCI vendor.
fn drm_cards(root: &Path) -> Vec<DrmCard> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut cards: Vec<(String, DrmCard)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let is_card = name
                .strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
            if !is_card {
                return None;
            }
            let device = e.path().join("device");
            let vendor = std::fs::read_to_string(device.join("vendor")).ok()?;
            Some((
                name,
                DrmCard {
                    vendor: vendor.trim().to_lowercase(),
                    device,
                },
            ))
        })
        .collect();
    cards.sort_by(|a, b| a.0.cmp(&b.0));
    cards.into_iter().map(|(_, c)| c).collect()
}

fn read_u64(p: &Path) -> Option<u64> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi_output() {
        let s = parse_nvidia_smi("NVIDIA GeForce RTX 4090, 1234, 24564, 37\nsecond, 1, 2, 3\n")
            .unwrap();
        assert_eq!(s.name, "NVIDIA GeForce RTX 4090");
        assert_eq!(s.used_mb, 1234);
        assert_eq!(s.total_mb, 24564);
        assert_eq!(s.util_pct, 37.0);
        assert!(parse_nvidia_smi("garbage").is_none());
        assert!(parse_nvidia_smi("").is_none());
    }

    #[test]
    fn reads_drm_cards_from_sysfs() {
        let root = std::env::temp_dir().join(format!("jw-drm-{}", uuid::Uuid::new_v4()));
        for (card, vendor) in [("card1", PCI_AMD), ("card0", PCI_INTEL)] {
            let dev = root.join(card).join("device");
            std::fs::create_dir_all(&dev).unwrap();
            std::fs::write(dev.join("vendor"), format!("{vendor}\n")).unwrap();
        }
        std::fs::create_dir_all(root.join("card1-DP-1")).unwrap();
        std::fs::write(
            root.join("card1/device/mem_info_vram_total"),
            (16 * 1024 * MB).to_string(),
        )
        .unwrap();

        let cards = drm_cards(&root);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].vendor, PCI_INTEL);
        assert_eq!(cards[1].vendor, PCI_AMD);
        assert_eq!(
            read_u64(&cards[1].device.join("mem_info_vram_total")).map(|b| b / MB),
            Some(16 * 1024)
        );
        std::fs::remove_dir_all(root).ok();
    }
}
