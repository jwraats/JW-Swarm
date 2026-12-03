//! JW Swarm Fleet Manager — orchestrator binary.

mod accounting;
mod admin;
mod api;
mod auth;
mod catalog;
mod db;
mod enrollment;
mod proto;
mod registry;
mod router;
mod state;
mod tunnel;

#[cfg(test)]
mod e2e_tests;

use std::net::SocketAddr;

use axum::Router;
use axum::middleware;
use axum::routing::{delete, get, post};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::catalog::Catalog;
use crate::db::Db;
use crate::state::AppState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let catalog_path =
        std::env::var("JW_CATALOG").unwrap_or_else(|_| "config/models.toml".to_string());
    let catalog = Catalog::load(&catalog_path)?;
    info!(
        "loaded catalog from {catalog_path} ({} models)",
        catalog.len()
    );

    let db_path = std::env::var("JW_DB").unwrap_or_else(|_| "fleet.db".to_string());
    let db = Db::connect(&db_path).await?;
    info!("database connected at {db_path}");

    let auth = auth::AuthConfig::from_env()?;
    if auth.api_open() {
        warn!(
            "no client API keys configured (JW_API_KEYS / JW_API_KEYS_FILE): /v1 is open to anyone who can reach it"
        );
    } else {
        info!(
            "client API key auth enabled ({} keys)",
            auth.api_key_count()
        );
    }
    if !auth.admin_enabled() {
        warn!("JW_ADMIN_TOKEN not set: /admin endpoints are disabled");
    }
    match &auth.node_identity_header {
        Some(h) => info!("node identity bound to the {h} header set by the TLS terminator"),
        None => warn!("JW_NODE_IDENTITY_HEADER not set: node_id is trusted as sent by the node"),
    }

    let state = AppState::new(catalog, db, auth);
    let app = build_router(state);

    let bind = std::env::var("JW_BIND").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let addr: SocketAddr = bind.parse()?;
    info!("Fleet Manager listening on {addr}");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

pub(crate) fn build_router(state: AppState) -> Router {
    let api = Router::new()
        .route("/v1/models", get(api::list_models))
        .route("/v1/chat/completions", post(api::chat_completions))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_api_key,
        ));

    let admin = Router::new()
        .route("/admin/nodes", get(admin::admin_nodes))
        .route("/admin/nodes/{path}", get(admin::admin_node_earnings))
        .route("/admin/leaderboard", get(admin::admin_leaderboard))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_admin,
        ));

    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/bootstrap/ca.crt", get(enrollment::download_ca))
        .route("/bootstrap/tokens", post(enrollment::create_token))
        .route("/bootstrap/enroll", post(enrollment::enroll_node))
        .route(
            "/admin/enrollment/tokens",
            get(enrollment::admin_list_tokens).post(enrollment::create_token),
        )
        .route(
            "/admin/enrollment/tokens/{token_hash}",
            delete(enrollment::admin_revoke_token),
        )
        .route("/node/connect", get(tunnel::node_connect))
        .merge(api)
        .merge(admin)
        .with_state(state)
}
