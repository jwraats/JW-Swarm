//! In-memory registry of connected nodes and in-flight requests.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use tokio::sync::mpsc;

use crate::proto::{Message, Metrics, Register, ScheduleStateValue};

/// An event streamed back from a node for an in-flight request.
#[derive(Debug, Clone)]
pub enum RequestEvent {
    Chunk(crate::proto::TokenChunk),
    Done(crate::proto::Done),
    Error(crate::proto::ProtoError),
}

/// Live state for a single connected node.
#[derive(Clone)]
pub struct NodeState {
    pub node_id: String,
    pub register: Register,
    pub metrics: Option<Metrics>,
    pub ready_models: Vec<String>,
    pub schedule_state: ScheduleStateValue,
    /// Outbound channel to the node's tunnel writer task.
    pub tx: mpsc::UnboundedSender<Message>,
}

impl NodeState {
    /// True if this node can currently serve the given model.
    pub fn can_serve(&self, model: &str) -> bool {
        self.schedule_state == ScheduleStateValue::Awake
            && self.ready_models.iter().any(|m| m == model)
    }
}

#[derive(Clone)]
pub(crate) struct PendingMeta {
    tx: mpsc::UnboundedSender<RequestEvent>,
    pub(crate) model: String,
    pub(crate) node_id: String,
}

#[derive(Default)]
struct Inner {
    nodes: HashMap<String, NodeState>,
    pending: HashMap<String, PendingMeta>,
}

/// Shared, cloneable registry handle.
#[derive(Clone, Default)]
pub struct Registry {
    inner: Arc<RwLock<Inner>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or replace a node, returning its id.
    pub fn upsert_node(&self, register: Register, tx: mpsc::UnboundedSender<Message>) {
        let mut inner = self.inner.write().unwrap();
        let node_id = register.node_id.clone();
        inner.nodes.insert(
            node_id.clone(),
            NodeState {
                node_id,
                register,
                metrics: None,
                ready_models: Vec::new(),
                schedule_state: ScheduleStateValue::Asleep,
                tx,
            },
        );
    }

    /// Remove a node and fail every request still in flight on it, so
    /// clients get an error instead of waiting forever.
    pub fn remove_node(&self, node_id: &str) {
        let orphaned: Vec<(String, mpsc::UnboundedSender<RequestEvent>)> = {
            let mut inner = self.inner.write().unwrap();
            inner.nodes.remove(node_id);
            inner
                .pending
                .iter()
                .filter(|(_, m)| m.node_id == node_id)
                .map(|(id, m)| (id.clone(), m.tx.clone()))
                .collect()
        };
        for (request_id, tx) in orphaned {
            let _ = tx.send(RequestEvent::Error(crate::proto::ProtoError {
                request_id,
                message: "node disconnected before completing the request".into(),
            }));
        }
    }

    pub fn update_metrics(&self, node_id: &str, metrics: Metrics, state: ScheduleStateValue) {
        let mut inner = self.inner.write().unwrap();
        if let Some(node) = inner.nodes.get_mut(node_id) {
            node.metrics = Some(metrics);
            node.schedule_state = state;
        }
    }

    pub fn update_ready_models(&self, node_id: &str, ready_models: Vec<String>) {
        let mut inner = self.inner.write().unwrap();
        if let Some(node) = inner.nodes.get_mut(node_id) {
            node.ready_models = ready_models;
        }
    }

    pub fn update_schedule(&self, node_id: &str, state: ScheduleStateValue) {
        let mut inner = self.inner.write().unwrap();
        if let Some(node) = inner.nodes.get_mut(node_id) {
            node.schedule_state = state;
        }
    }

    /// Snapshot of all current nodes.
    ///
    /// `metrics.in_flight` is raised to the number of requests this Fleet
    /// Manager has dispatched to the node and not yet seen finish, so routing
    /// spreads load even when a node under-reports between heartbeats.
    pub fn snapshot(&self) -> Vec<NodeState> {
        let inner = self.inner.read().unwrap();
        let mut counts: HashMap<&str, u32> = HashMap::new();
        for m in inner.pending.values() {
            *counts.entry(m.node_id.as_str()).or_default() += 1;
        }
        inner
            .nodes
            .values()
            .cloned()
            .map(|mut n| {
                let pending = counts.get(n.node_id.as_str()).copied().unwrap_or(0);
                if let Some(m) = n.metrics.as_mut() {
                    m.in_flight = m.in_flight.max(pending);
                }
                n
            })
            .collect()
    }

    /// Distinct set of models that have at least one ready, awake node.
    pub fn available_models(&self) -> Vec<String> {
        let inner = self.inner.read().unwrap();
        let mut models: Vec<String> = inner
            .nodes
            .values()
            .filter(|n| n.schedule_state == ScheduleStateValue::Awake)
            .flat_map(|n| n.ready_models.clone())
            .collect();
        models.sort();
        models.dedup();
        models
    }

    /// Get a clone of a node's outbound sender.
    pub fn node_sender(&self, node_id: &str) -> Option<mpsc::UnboundedSender<Message>> {
        self.inner
            .read()
            .unwrap()
            .nodes
            .get(node_id)
            .map(|n| n.tx.clone())
    }

    /// Get a node's GPU vendor (from its registration).
    pub fn node_vendor(&self, node_id: &str) -> Option<crate::proto::GpuVendor> {
        self.inner
            .read()
            .unwrap()
            .nodes
            .get(node_id)
            .map(|n| n.register.gpu.vendor)
    }

    pub fn register_request(
        &self,
        request_id: String,
        model: String,
        node_id: String,
        tx: mpsc::UnboundedSender<RequestEvent>,
    ) {
        self.inner
            .write()
            .unwrap()
            .pending
            .insert(request_id, PendingMeta { tx, model, node_id });
    }

    pub fn complete_request(&self, request_id: &str) {
        self.inner.write().unwrap().pending.remove(request_id);
    }

    pub fn get_pending(&self, request_id: &str) -> Option<PendingMeta> {
        self.inner.read().unwrap().pending.get(request_id).cloned()
    }

    pub fn dispatch_event(&self, request_id: &str, event: RequestEvent) {
        let tx = {
            let inner = self.inner.read().unwrap();
            inner.pending.get(request_id).map(|m| m.tx.clone())
        };
        if let Some(tx) = tx {
            let _ = tx.send(event);
        }
    }
}
