//! Real llama.cpp inference backend — Linux mirror of the macOS `LlamaBackend`.
//!
//! A dedicated worker thread owns the llama.cpp backend and all resident
//! models; jobs are queued over a channel and token chunks stream back through
//! the tunnel's outbound sender. Resident models are managed LRU-style within
//! the configured memory budget, mirroring the macOS behavior.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::{LlamaChatMessage, LlamaModel};
use llama_cpp_2::sampling::LlamaSampler;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::proto::{Done, Message, PromptDispatch, ProtoError, TokenChunk, Usage};
use crate::request::{GenerationRequest, StopFilter};

/// Owner-controlled limits applied by the backend.
#[derive(Debug, Clone, Copy)]
pub struct BackendSettings {
    /// Resident model budget (MB). Applies to VRAM when layers are offloaded.
    pub memory_limit_mb: u64,
    /// Layers to offload to the GPU; `u32::MAX` offloads all, 0 is CPU only.
    pub gpu_layers: u32,
    /// Best-effort GPU duty cycle, 1..=100.
    pub gpu_power_pct: u8,
    /// Upper bound on the context window per request (tokens).
    pub max_context: u32,
}

/// A downloaded, verified model that fits the memory budget.
#[derive(Debug, Clone)]
struct ReadyModel {
    dir: PathBuf,
    context_length: u32,
}

/// Cumulative token accounting for a single model.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModelTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
}

/// Rolling throughput statistics across all completions.
#[derive(Debug, Clone, Copy, Default)]
pub struct BackendStats {
    pub avg_tps: f64,
    #[allow(dead_code)]
    pub last_tps: f64,
}

#[derive(Default)]
struct SharedState {
    /// Models that are downloaded, verified and within the memory budget.
    ready: HashMap<String, ReadyModel>,
    /// Requests queued or running on the worker.
    in_flight: u32,
    /// Ids of models currently resident in memory (LRU order, oldest first).
    loaded_order: Vec<String>,
    total_completion_tokens: u64,
    total_generation_seconds: f64,
    last_tps: f64,
    token_usage: HashMap<String, ModelTokenUsage>,
}

struct Job {
    pd: PromptDispatch,
    send: mpsc::UnboundedSender<String>,
}

pub struct BackendManager {
    shared: Arc<Mutex<SharedState>>,
    jobs: std::sync::mpsc::Sender<Job>,
    memory_limit_mb: u64,
}

impl BackendManager {
    pub fn new(settings: BackendSettings) -> Self {
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let (jobs, rx) = std::sync::mpsc::channel::<Job>();
        let worker_shared = shared.clone();
        std::thread::Builder::new()
            .name("llama-backend".into())
            .spawn(move || worker_loop(rx, worker_shared, settings))
            .expect("spawn llama backend worker");
        Self {
            shared,
            jobs,
            memory_limit_mb: settings.memory_limit_mb,
        }
    }

    /// Requests queued or running right now.
    pub fn in_flight(&self) -> u32 {
        self.shared.lock().unwrap().in_flight
    }

    /// Register a downloaded model, but only if its on-disk artifact fits within
    /// the configured memory budget. Oversized models are skipped so they are
    /// never advertised as ready, mirroring the macOS backend behavior.
    pub fn register(&self, id: String, dir: PathBuf, context_length: u32) {
        match model_file(&dir).and_then(|f| file_size_mb(&f)) {
            Some(size_mb) if size_mb > self.memory_limit_mb => {
                warn!(
                    "skip {}: artifact {}MB exceeds memory limit {}MB",
                    id, size_mb, self.memory_limit_mb
                );
                self.shared.lock().unwrap().ready.remove(&id);
            }
            Some(_) => {
                self.shared.lock().unwrap().ready.insert(
                    id,
                    ReadyModel {
                        dir,
                        context_length,
                    },
                );
            }
            None => {
                warn!("skip {}: no model artifact found in {}", id, dir.display());
                self.shared.lock().unwrap().ready.remove(&id);
            }
        }
    }

    /// Sorted list of ready (registered, fitting) model ids.
    pub fn ready(&self) -> Vec<String> {
        let s = self.shared.lock().unwrap();
        let mut ids: Vec<String> = s.ready.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Models currently resident in memory (LRU order, oldest first).
    pub fn loaded_models(&self) -> Vec<String> {
        self.shared.lock().unwrap().loaded_order.clone()
    }

    /// Rolling average and most recent tokens/second.
    pub fn stats(&self) -> BackendStats {
        let s = self.shared.lock().unwrap();
        let avg = if s.total_generation_seconds > 0.0 {
            s.total_completion_tokens as f64 / s.total_generation_seconds
        } else {
            0.0
        };
        BackendStats {
            avg_tps: avg,
            last_tps: s.last_tps,
        }
    }

    /// Cumulative input/output token counts per model since the process started.
    #[allow(dead_code)]
    pub fn token_usage(&self) -> HashMap<String, ModelTokenUsage> {
        self.shared.lock().unwrap().token_usage.clone()
    }

    /// Queue a prompt for generation on the backend worker thread. Token
    /// chunks and the final Done/Error message stream through `send`.
    pub fn dispatch(&self, pd: &PromptDispatch, send: mpsc::UnboundedSender<String>) {
        let rid = pd.request_id.clone();
        if !self.shared.lock().unwrap().ready.contains_key(&pd.model) {
            let _ = send.send(
                Message::Error(ProtoError {
                    request_id: rid,
                    message: format!("Model file missing for {}", pd.model),
                })
                .to_json()
                .unwrap(),
            );
            warn!("dispatch rejected for {}: model not ready", pd.model);
            return;
        }
        self.shared.lock().unwrap().in_flight += 1;
        if self
            .jobs
            .send(Job {
                pd: pd.clone(),
                send: send.clone(),
            })
            .is_err()
        {
            self.shared.lock().unwrap().in_flight -= 1;
            let _ = send.send(
                Message::Error(ProtoError {
                    request_id: rid,
                    message: "backend worker unavailable".into(),
                })
                .to_json()
                .unwrap(),
            );
        }
    }
}

/// Returns the model artifact within `dir`: prefer a `.gguf` file, then the
/// legacy `weights.bin`, then any file that is not the `sha256` marker.
fn model_file(dir: &Path) -> Option<PathBuf> {
    let entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    if let Some(gguf) = entries.iter().find(|p| {
        p.extension()
            .map(|e| e.eq_ignore_ascii_case("gguf"))
            .unwrap_or(false)
    }) {
        return Some(gguf.clone());
    }
    let bin = dir.join("weights.bin");
    if bin.exists() {
        return Some(bin);
    }
    entries
        .into_iter()
        .find(|p| p.file_name().map(|n| n != "sha256").unwrap_or(false))
}

fn file_size_mb(file: &Path) -> Option<u64> {
    std::fs::metadata(file)
        .ok()
        .map(|m| m.len().div_ceil(1024 * 1024))
        .map(|mb| mb.max(1))
}

struct LoadedModel {
    model: LlamaModel,
    resident_size_mb: u64,
}

fn worker_loop(
    rx: std::sync::mpsc::Receiver<Job>,
    shared: Arc<Mutex<SharedState>>,
    settings: BackendSettings,
) {
    let backend = match LlamaBackend::init() {
        Ok(b) => b,
        Err(e) => {
            warn!("llama backend init failed: {e}");
            return;
        }
    };
    for d in llama_cpp_2::list_llama_ggml_backend_devices() {
        info!(
            "llama.cpp device {}: {} ({}, {} MB)",
            d.name,
            d.description,
            d.backend,
            d.memory_total / (1024 * 1024)
        );
    }

    let mut loaded: HashMap<String, LoadedModel> = HashMap::new();

    while let Ok(job) = rx.recv() {
        let rid = job.pd.request_id.clone();
        match generate(
            &backend,
            &mut loaded,
            &shared,
            &settings,
            &job.pd,
            &job.send,
        ) {
            Ok(()) => {}
            Err(e) => {
                let msg = e.to_string();
                let _ = job.send.send(
                    Message::Error(ProtoError {
                        request_id: rid.clone(),
                        message: msg.clone(),
                    })
                    .to_json()
                    .unwrap(),
                );
                warn!("dispatch error for {rid}: {msg}");
            }
        }
        let mut st = shared.lock().unwrap();
        st.in_flight = st.in_flight.saturating_sub(1);
    }
}

/// Unload least-recently-used models until resident memory (plus an optional
/// reservation) fits the budget. The preferred model is never evicted.
fn trim_loaded_to_budget(
    loaded: &mut HashMap<String, LoadedModel>,
    shared: &Arc<Mutex<SharedState>>,
    memory_limit_mb: u64,
    preferred: Option<&str>,
    reserving_mb: u64,
) {
    loop {
        let resident: u64 = loaded
            .iter()
            .filter(|(id, _)| Some(id.as_str()) != preferred)
            .map(|(_, m)| m.resident_size_mb)
            .sum();
        if resident + reserving_mb <= memory_limit_mb {
            return;
        }
        let candidate = {
            let s = shared.lock().unwrap();
            s.loaded_order
                .iter()
                .find(|id| Some(id.as_str()) != preferred && loaded.contains_key(*id))
                .cloned()
        };
        let Some(id) = candidate else { return };
        loaded.remove(&id);
        shared.lock().unwrap().loaded_order.retain(|x| x != &id);
        info!(
            "unloaded {} due to resident memory budget {}MB",
            id, memory_limit_mb
        );
    }
}

fn touch_loaded(shared: &Arc<Mutex<SharedState>>, id: &str) {
    let mut s = shared.lock().unwrap();
    s.loaded_order.retain(|x| x != id);
    s.loaded_order.push(id.to_string());
}

fn generate(
    backend: &LlamaBackend,
    loaded: &mut HashMap<String, LoadedModel>,
    shared: &Arc<Mutex<SharedState>>,
    settings: &BackendSettings,
    pd: &PromptDispatch,
    send: &mpsc::UnboundedSender<String>,
) -> Result<(), anyhow::Error> {
    let memory_limit_mb = settings.memory_limit_mb;
    let model_id = &pd.model;
    let entry = shared
        .lock()
        .unwrap()
        .ready
        .get(model_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Model file missing for {model_id}"))?;

    // Ensure the model is resident, evicting older models to fit the budget.
    if !loaded.contains_key(model_id) {
        let file = model_file(&entry.dir)
            .ok_or_else(|| anyhow::anyhow!("Model file missing for {model_id}"))?;
        let size_mb = file_size_mb(&file)
            .ok_or_else(|| anyhow::anyhow!("Model file missing for {model_id}"))?;
        if size_mb > memory_limit_mb {
            anyhow::bail!(
                "Model {model_id} is {size_mb}MB, over configured memory limit {memory_limit_mb}MB"
            );
        }
        trim_loaded_to_budget(loaded, shared, memory_limit_mb, None, size_mb);
        info!(
            "loading {} from {} (gpu layers: {})",
            model_id,
            file.display(),
            settings.gpu_layers
        );
        let params = LlamaModelParams::default().with_n_gpu_layers(settings.gpu_layers);
        let model = LlamaModel::load_from_file(backend, &file, &params)
            .map_err(|e| anyhow::anyhow!("Failed to load model {model_id}: {e}"))?;
        loaded.insert(
            model_id.clone(),
            LoadedModel {
                model,
                resident_size_mb: size_mb,
            },
        );
    }
    touch_loaded(shared, model_id);
    trim_loaded_to_budget(loaded, shared, memory_limit_mb, Some(model_id), 0);

    let req = GenerationRequest::from_payload(&pd.payload);
    let item = loaded.get(model_id).expect("model loaded above");
    let started = Instant::now();
    let vocab = item.model.vocab();

    // Apply the model's chat template when it has one; otherwise fall back to
    // a plain transcript. Templated prompts contain special tokens as text,
    // so they are parsed as special tokens (as llama-server does).
    let (prompt, templated) = render_prompt(&item.model, &req);
    let tokens = vocab.tokenize(prompt.as_bytes(), !templated, templated);
    if tokens.is_empty() {
        anyhow::bail!("Failed to tokenize input");
    }

    let n_ctx = entry.context_length.min(settings.max_context).max(256);
    if tokens.len() as u32 >= n_ctx {
        anyhow::bail!(
            "prompt is {} tokens, which does not fit the {n_ctx}-token context",
            tokens.len()
        );
    }
    let room = n_ctx - tokens.len() as u32;
    let max_tokens = req.max_tokens.unwrap_or(room).min(room);

    let n_batch = (tokens.len() as u32).clamp(512, n_ctx);
    let ctx_params = LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(n_ctx))
        .with_n_batch(n_batch);
    let mut ctx = item
        .model
        .new_context(backend, ctx_params)
        .map_err(|e| anyhow::anyhow!("Failed to create context for {model_id}: {e}"))?;

    let mut batch = LlamaBatch::new(n_batch as usize, 1);
    // Feed the prompt in n_batch-sized chunks.
    for (chunk_index, chunk) in tokens.chunks(n_batch as usize).enumerate() {
        batch.clear();
        let base = chunk_index * n_batch as usize;
        for (i, t) in chunk.iter().enumerate() {
            let pos = base + i;
            batch.add(*t, pos as i32, &[0], pos == tokens.len() - 1)?;
        }
        ctx.decode(&mut batch)
            .map_err(|e| anyhow::anyhow!("Decoding failed: {e}"))?;
    }

    let mut sampler = build_sampler(&req);
    let mut decoder = encoding_rs::UTF_8.new_decoder();
    let mut stop = StopFilter::new(req.stop.clone());
    let mut completion_tokens: u32 = 0;
    let mut chunk_index: u32 = 0;
    let mut finish_reason = "length";
    let mut emit = |text: String| -> Result<(), anyhow::Error> {
        if !text.is_empty() {
            let _ = send.send(
                Message::TokenChunk(TokenChunk {
                    request_id: pd.request_id.clone(),
                    delta: text,
                    index: chunk_index,
                })
                .to_json()?,
            );
            chunk_index += 1;
        }
        Ok(())
    };

    for n_cur in (tokens.len() as i32..).take(max_tokens as usize) {
        let step_started = Instant::now();
        let token = sampler.sample(&ctx, batch.n_tokens() - 1);
        sampler.accept(token);
        if vocab.is_eog(token) {
            finish_reason = "stop";
            break;
        }

        let bytes = vocab.token_to_piece(token, false, None);
        let cap = decoder
            .max_utf8_buffer_length(bytes.len())
            .unwrap_or(bytes.len() * 3 + 4);
        let mut piece = String::with_capacity(cap);
        let _ = decoder.decode_to_string(&bytes, &mut piece, false);
        completion_tokens += 1;
        emit(stop.push(&piece))?;
        if stop.stopped() {
            finish_reason = "stop";
            break;
        }

        batch.clear();
        batch.add(token, n_cur, &[0], true)?;
        ctx.decode(&mut batch)
            .map_err(|e| anyhow::anyhow!("Decoding failed: {e}"))?;
        throttle(settings.gpu_power_pct, step_started.elapsed());
    }
    emit(stop.finish())?;

    let elapsed = started.elapsed().as_secs_f64();
    {
        let mut s = shared.lock().unwrap();
        if elapsed > 0.0 && completion_tokens > 0 {
            s.last_tps = completion_tokens as f64 / elapsed;
            s.total_completion_tokens += completion_tokens as u64;
            s.total_generation_seconds += elapsed;
        }
        let usage = s.token_usage.entry(model_id.clone()).or_default();
        usage.input_tokens += tokens.len() as u64;
        usage.output_tokens += completion_tokens as u64;
        usage.requests += 1;
    }

    let _ = send.send(
        Message::Done(Done {
            request_id: pd.request_id.clone(),
            usage: Usage {
                prompt_tokens: tokens.len() as u32,
                completion_tokens,
                total_tokens: tokens.len() as u32 + completion_tokens,
            },
            finish_reason: Some(finish_reason.to_string()),
        })
        .to_json()?,
    );
    info!(
        "done {} on {}: {} prompt + {} completion tokens in {:.2}s ({finish_reason})",
        pd.request_id,
        model_id,
        tokens.len(),
        completion_tokens,
        elapsed
    );
    Ok(())
}

/// Render the chat messages with the model's own chat template, falling back
/// to a plain transcript. Returns the prompt and whether a template was used.
fn render_prompt(model: &LlamaModel, req: &GenerationRequest) -> (String, bool) {
    if req.messages.is_empty() {
        return (req.fallback_prompt(), false);
    }
    let templated = model.chat_template(None).ok().and_then(|tmpl| {
        let msgs: Vec<LlamaChatMessage> = req
            .messages
            .iter()
            .filter_map(|m| LlamaChatMessage::new(m.role.clone(), m.content.clone()).ok())
            .collect();
        model.apply_chat_template(&tmpl, &msgs, true).ok()
    });
    match templated {
        Some(p) => (p, true),
        None => (req.fallback_prompt(), false),
    }
}

/// Sampler chain for the request: greedy at temperature 0, otherwise
/// top-p + temperature + seeded random sampling.
fn build_sampler(req: &GenerationRequest) -> LlamaSampler {
    if req.temperature <= 0.0 {
        return LlamaSampler::greedy();
    }
    let seed = req.seed.unwrap_or_else(rand_seed);
    LlamaSampler::chain_simple([
        LlamaSampler::top_k(40),
        LlamaSampler::top_p(req.top_p, 1),
        LlamaSampler::temp(req.temperature),
        LlamaSampler::dist(seed),
    ])
}

fn rand_seed() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ d.as_secs() as u32)
        .unwrap_or(0)
}

/// Best-effort GPU power limit: after each token, idle for long enough that
/// the device is busy only `pct`% of the time. 100 disables throttling.
fn throttle(pct: u8, busy: Duration) {
    if let Some(idle) = throttle_delay(pct, busy) {
        std::thread::sleep(idle);
    }
}

fn throttle_delay(pct: u8, busy: Duration) -> Option<Duration> {
    let pct = pct.clamp(1, 100) as u32;
    if pct >= 100 {
        return None;
    }
    Some(busy * (100 - pct) / pct)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("jw-node-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn model_file_prefers_gguf() {
        let d = tmpdir();
        std::fs::write(d.join("sha256"), "x").unwrap();
        std::fs::write(d.join("weights.bin"), "x").unwrap();
        std::fs::write(d.join("Model.GGUF"), "x").unwrap();
        assert_eq!(model_file(&d), Some(d.join("Model.GGUF")));
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn model_file_falls_back_to_weights_bin_and_ignores_marker() {
        let d = tmpdir();
        std::fs::write(d.join("sha256"), "x").unwrap();
        assert_eq!(model_file(&d), None);
        std::fs::write(d.join("weights.bin"), "x").unwrap();
        assert_eq!(model_file(&d), Some(d.join("weights.bin")));
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn file_size_rounds_up_to_whole_mb() {
        let d = tmpdir();
        let f = d.join("f");
        std::fs::write(&f, vec![0u8; 10]).unwrap();
        assert_eq!(file_size_mb(&f), Some(1));
        std::fs::write(&f, vec![0u8; 1024 * 1024 + 1]).unwrap();
        assert_eq!(file_size_mb(&f), Some(2));
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn throttle_scales_idle_time() {
        let busy = Duration::from_millis(30);
        assert_eq!(throttle_delay(100, busy), None);
        assert_eq!(throttle_delay(200, busy), None);
        assert_eq!(throttle_delay(50, busy), Some(Duration::from_millis(30)));
        assert_eq!(throttle_delay(25, busy), Some(Duration::from_millis(90)));
        assert_eq!(throttle_delay(0, busy), Some(Duration::from_millis(2970)));
    }

    #[test]
    fn greedy_at_zero_temperature() {
        let req = GenerationRequest::from_payload(&json!({ "temperature": 0 }));
        assert_eq!(req.temperature, 0.0);
        // Building either sampler must not panic.
        let _ = build_sampler(&req);
        let _ = build_sampler(&GenerationRequest::from_payload(&json!({ "seed": 1 })));
    }
}
