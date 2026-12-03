use chrono::Timelike;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{info, warn};

mod backend;
mod config;
mod enroll;
mod gpu;
mod models;
mod proto;
mod request;
mod tunnel;

use proto::{
    Backend, GpuInfo, GpuVendor, Heartbeat, Message, ModelStatus, OsKind, OwnerLimits, Register,
    ScheduleState, ScheduleStateValue,
};

struct State {
    config: config::Config,
    gpu: Option<gpu::GpuInfo>,
}

/// Tracks in-flight downloads and failed catalog fingerprints so a model is
/// neither downloaded twice concurrently nor endlessly retried against the
/// same catalog entry — mirrors the macOS coordinator.
#[derive(Default)]
struct DownloadTracker {
    downloading: HashSet<String>,
    /// model id -> (download_url, sha256) of the last failed attempt.
    failed: HashMap<String, (String, String)>,
}

#[tokio::main]
async fn main() -> Result<(), anyhow::Error> {
    // reqwest is built without a bundled crypto provider; use aws-lc-rs (rustls' default, with post-quantum key exchange) process-wide
    // so HTTP (enrollment, model downloads) and the tunnel share one TLS backend.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|v| v.as_str()) == Some("enroll") {
        let enroll_args = enroll::parse_args(&args[2..])?;
        enroll::run(enroll_args).await?;
        return Ok(());
    }

    let config = config::Config::load()?;
    info!(
        "JW Swarm Node v{} (id={})",
        env!("CARGO_PKG_VERSION"),
        config.node_id
    );

    let gpu = gpu::detect();
    match &gpu {
        Some(g) => info!(
            "GPU: {} ({:?}, {} MB)",
            g.name,
            g.vendor,
            g.vram_mb
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".into())
        ),
        None => info!("no GPU detected; inference runs on the CPU"),
    }
    let state = State {
        config: config.clone(),
        gpu,
    };
    let settings = backend::BackendSettings {
        memory_limit_mb: config.limits.memory_limit_mb,
        gpu_layers: config.limits.gpu_layers.unwrap_or(u32::MAX),
        gpu_power_pct: config.limits.gpu_power_pct.clamp(1, 100),
        max_context: config.limits.max_context,
    };
    info!(
        "limits: memory {} MB, gpu layers {}, gpu power {}%, max context {}",
        settings.memory_limit_mb,
        if settings.gpu_layers == u32::MAX {
            "all".to_string()
        } else {
            settings.gpu_layers.to_string()
        },
        settings.gpu_power_pct,
        settings.max_context
    );
    let bf = Arc::new(backend::BackendManager::new(settings));
    run(state, bf).await;
    Ok(())
}

async fn run(state: State, bf: Arc<backend::BackendManager>) {
    let md = state.config.model_dir();
    std::fs::create_dir_all(&md).ok();

    let (handle, mut inb) = tunnel::Tunnel {
        fleet_url: state.config.fleet_url.clone(),
        node_cert: state.config.node_cert.clone(),
        ca_cert: state.config.ca_cert.clone(),
    }
    .run_loop();

    send_reg(&handle, &state);
    let _ = handle
        .outbound
        .send(Message::CatalogRequest.to_json().unwrap());

    let tracker = Arc::new(Mutex::new(DownloadTracker::default()));
    let mut catalog: HashMap<String, proto::CatalogModel> = HashMap::new();
    let mut connected_rx = handle.connected.clone();
    let mut sched = if is_awake(&state.config.schedule) {
        ScheduleStateValue::Awake
    } else {
        ScheduleStateValue::Asleep
    };
    let mut hb = tokio::time::interval(Duration::from_secs(30));
    // Schedule transitions (and the end of a drain) are checked more often
    // than heartbeats so a node goes to sleep promptly once idle.
    let mut sched_tick = tokio::time::interval(Duration::from_secs(5));
    // Re-request the catalog periodically while no models are ready, mirroring
    // the macOS catalog poll task.
    let mut repoll = tokio::time::interval(Duration::from_secs(60));

    loop {
        tokio::select! {
            _ = hb.tick() => {
                send_hb(&handle, &state, &bf, sched);
            }
            _ = sched_tick.tick() => {
                let next = next_schedule_state(sched, is_awake(&state.config.schedule), bf.in_flight());
                if next != sched {
                    sched = next;
                    send_schedule_state(&handle, &state.config, sched);
                    send_hb(&handle, &state, &bf, sched);
                }
            }
            _ = repoll.tick() => {
                if *connected_rx.borrow() && bf.ready().is_empty() {
                    let _ = handle.outbound.send(Message::CatalogRequest.to_json().unwrap());
                    info!("catalog re-poll: no ready models yet");
                }
            }
            changed = connected_rx.changed() => {
                if changed.is_err() {
                    warn!("tunnel gone");
                    break;
                }
                if *connected_rx.borrow() {
                    info!("tunnel connected; re-registering");
                    send_reg(&handle, &state);
                    let _ = handle.outbound.send(Message::CatalogRequest.to_json().unwrap());
                    send_hb(&handle, &state, &bf, sched);
                    send_model_status(&handle.outbound, &state.config.node_id, &bf);
                }
            }
            json = inb.recv() => {
                match json {
                    Some(s) => {
                        if let Err(e) = handle_msg(&handle, &state, &bf, &md, &tracker, &mut catalog, &s).await {
                            warn!("msg err: {e}");
                        }
                    }
                    None => {
                        warn!("tunnel gone");
                        break;
                    }
                }
            }
        }
    }
}

/// Schedule state machine. Leaving the awake window first drains: the node
/// reports `draining` (the Fleet Manager stops routing to it) until in-flight
/// requests finish, then `asleep`.
fn next_schedule_state(
    current: ScheduleStateValue,
    window_awake: bool,
    in_flight: u32,
) -> ScheduleStateValue {
    use ScheduleStateValue::*;
    match (window_awake, current) {
        (true, _) => Awake,
        (false, Awake) | (false, Draining) if in_flight > 0 => Draining,
        (false, _) => Asleep,
    }
}

/// Whether the configured awake window currently applies. Empty or unparsable
/// bounds mean the node is always awake. Windows may wrap midnight.
fn is_awake(s: &config::Schedule) -> bool {
    let now = chrono::Local::now();
    is_awake_at(s, now.hour() * 60 + now.minute())
}

/// Pure form of [`is_awake`] for a given minute of the day (0..1440).
fn is_awake_at(s: &config::Schedule, cur: u32) -> bool {
    let (Some(from), Some(until)) = (parse_hhmm(&s.awake_from), parse_hhmm(&s.awake_until)) else {
        return true;
    };
    if from == until {
        return true;
    }
    if from < until {
        cur >= from && cur < until
    } else {
        cur >= from || cur < until
    }
}

fn parse_hhmm(v: &str) -> Option<u32> {
    let (h, m) = v.trim().split_once(':')?;
    let h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

fn send_reg(h: &tunnel::TunnelHandle, s: &State) {
    // Without a detected GPU the node still registers as NVIDIA so it gets
    // the GGUF catalog variants; llama.cpp then runs on the CPU.
    let gpu = GpuInfo {
        vendor: s.gpu.as_ref().map_or(GpuVendor::Nvidia, |g| g.vendor),
        name: s
            .gpu
            .as_ref()
            .map_or_else(|| "CPU".to_string(), |g| g.name.clone()),
        vram_mb: s
            .gpu
            .as_ref()
            .and_then(|g| g.vram_mb)
            .unwrap_or(s.config.limits.memory_limit_mb),
    };
    let lim = OwnerLimits {
        gpu_power_pct: s.config.limits.gpu_power_pct,
        memory_limit_mb: s.config.limits.memory_limit_mb,
    };
    let reg = Register {
        node_id: s.config.node_id.clone(),
        hostname: s.config.hostname.clone(),
        os: OsKind::Linux,
        gpu,
        limits: lim,
        selected_models: s.config.selected_models.clone(),
    };
    let _ = h.outbound.send(Message::Register(reg).to_json().unwrap());
    info!("queued Register");
}

fn send_hb(
    h: &tunnel::TunnelHandle,
    s: &State,
    bf: &backend::BackendManager,
    sched: ScheduleStateValue,
) {
    let c = &s.config;
    let mut m = gpu::metrics(s.gpu.as_ref().map_or(GpuVendor::Nvidia, |g| g.vendor));
    m.tps = bf.stats().avg_tps;
    m.latency_ms = h.latency_ms().unwrap_or(0.0);
    m.in_flight = bf.in_flight();
    let _ = h.outbound.send(
        Message::Heartbeat(Heartbeat {
            node_id: c.node_id.clone(),
            metrics: m,
            schedule_state: sched,
        })
        .to_json()
        .unwrap(),
    );
}

fn send_schedule_state(h: &tunnel::TunnelHandle, c: &config::Config, st: ScheduleStateValue) {
    let _ = h.outbound.send(
        Message::ScheduleState(ScheduleState {
            node_id: c.node_id.clone(),
            state: st,
        })
        .to_json()
        .unwrap(),
    );
    info!("schedule state changed: {:?}", st);
}

fn send_model_status(
    out: &tokio::sync::mpsc::UnboundedSender<String>,
    node_id: &str,
    bf: &backend::BackendManager,
) {
    let ready = bf.ready();
    let _ = out.send(
        Message::ModelStatus(ModelStatus {
            node_id: node_id.to_string(),
            ready_models: ready,
        })
        .to_json()
        .unwrap(),
    );
}

async fn handle_msg(
    h: &tunnel::TunnelHandle,
    s: &State,
    bf: &Arc<backend::BackendManager>,
    md: &std::path::Path,
    tracker: &Arc<Mutex<DownloadTracker>>,
    cat: &mut HashMap<String, proto::CatalogModel>,
    json: &str,
) -> Result<(), anyhow::Error> {
    let msg = Message::from_json(json)?;
    match msg {
        Message::CatalogResponse(cr) => {
            info!("+{} models", cr.models.len());
            cat.clear();
            for m in &cr.models {
                cat.insert(m.id.clone(), m.clone());
            }

            for m in &cr.models {
                let selected =
                    s.config.selected_models.is_empty() || s.config.selected_models.contains(&m.id);
                if !selected {
                    continue;
                }
                if m.backend != Backend::LlamaCpp {
                    warn!(
                        "skipping {}: backend {:?} is not supported by the Linux node",
                        m.id, m.backend
                    );
                    continue;
                }
                if bf.ready().contains(&m.id) {
                    continue;
                }
                {
                    let mut t = tracker.lock().unwrap();
                    if t.downloading.contains(&m.id) {
                        continue;
                    }
                    let fingerprint = (m.download_url.clone(), m.sha256.clone());
                    if t.failed.get(&m.id) == Some(&fingerprint) {
                        continue;
                    }
                    t.downloading.insert(m.id.clone());
                }

                // Download in the background so heartbeats and dispatches keep
                // flowing while large artifacts stream in (macOS parity).
                let m = m.clone();
                let md = md.to_path_buf();
                let bf = bf.clone();
                let tracker = tracker.clone();
                let out = h.outbound.clone();
                let node_id = s.config.node_id.clone();
                tokio::spawn(async move {
                    let mut last_logged: i32 = -10;
                    let result = models::download_model(&m, &md, |fraction| {
                        let pct = (fraction * 100.0) as i32;
                        if pct >= last_logged + 10 {
                            last_logged = pct;
                            info!("download {}: {}%", m.id, pct);
                        }
                    })
                    .await;
                    match result {
                        Ok(dir) => {
                            tracker.lock().unwrap().downloading.remove(&m.id);
                            tracker.lock().unwrap().failed.remove(&m.id);
                            bf.register(m.id.clone(), dir, m.context_length);
                            send_model_status(&out, &node_id, &bf);
                        }
                        Err(e) => {
                            let mut t = tracker.lock().unwrap();
                            t.downloading.remove(&m.id);
                            t.failed
                                .insert(m.id.clone(), (m.download_url.clone(), m.sha256.clone()));
                            drop(t);
                            warn!("dl {} failed for {}: {e}", m.id, m.download_url);
                        }
                    }
                });
            }

            send_model_status(&h.outbound, &s.config.node_id, bf);
        }
        Message::PromptDispatch(ref pd) => {
            info!(
                "dispatch {} (loaded={:?})",
                pd.request_id,
                bf.loaded_models()
            );
            bf.dispatch(pd, h.outbound.clone());
        }
        Message::Error(ref e) => warn!("srv err {}: {}", e.request_id, e.message),
        _ => {
            warn!("unexpected msg type");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sched(from: &str, until: &str) -> config::Schedule {
        config::Schedule {
            awake_from: from.into(),
            awake_until: until.into(),
        }
    }

    #[test]
    fn parses_hhmm() {
        assert_eq!(parse_hhmm("00:00"), Some(0));
        assert_eq!(parse_hhmm(" 07:30 "), Some(450));
        assert_eq!(parse_hhmm("23:59"), Some(1439));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("12:60"), None);
        assert_eq!(parse_hhmm("noon"), None);
        assert_eq!(parse_hhmm(""), None);
    }

    #[test]
    fn empty_or_invalid_schedule_is_always_awake() {
        for m in [0, 600, 1439] {
            assert!(is_awake_at(&sched("", ""), m));
            assert!(is_awake_at(&sched("bad", "07:00"), m));
            assert!(is_awake_at(&sched("08:00", "08:00"), m));
        }
    }

    #[test]
    fn daytime_window() {
        let s = sched("09:00", "17:00");
        assert!(!is_awake_at(&s, 8 * 60 + 59));
        assert!(is_awake_at(&s, 9 * 60));
        assert!(is_awake_at(&s, 16 * 60 + 59));
        assert!(!is_awake_at(&s, 17 * 60));
    }

    #[test]
    fn drains_before_sleeping() {
        use ScheduleStateValue::*;
        assert_eq!(next_schedule_state(Awake, true, 3), Awake);
        assert_eq!(next_schedule_state(Awake, false, 2), Draining);
        assert_eq!(next_schedule_state(Draining, false, 1), Draining);
        assert_eq!(next_schedule_state(Draining, false, 0), Asleep);
        assert_eq!(next_schedule_state(Awake, false, 0), Asleep);
        assert_eq!(next_schedule_state(Asleep, false, 5), Asleep);
        assert_eq!(next_schedule_state(Asleep, true, 0), Awake);
        assert_eq!(next_schedule_state(Draining, true, 1), Awake);
    }

    #[test]
    fn window_wrapping_midnight() {
        let s = sched("22:00", "07:00");
        assert!(is_awake_at(&s, 23 * 60));
        assert!(is_awake_at(&s, 0));
        assert!(is_awake_at(&s, 6 * 60 + 59));
        assert!(!is_awake_at(&s, 7 * 60));
        assert!(!is_awake_at(&s, 12 * 60));
        assert!(is_awake_at(&s, 22 * 60));
    }
}
