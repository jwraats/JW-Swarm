//! Authentication for the client API, the admin API and node tunnels.
//!
//! - `/v1/*` (OpenAI API): `Authorization: Bearer <key>` where `<key>` is one of
//!   the configured client API keys (`JW_API_KEYS` / `JW_API_KEYS_FILE`).
//!   With no keys configured the API is open and a warning is logged at
//!   startup, which keeps local development simple.
//! - `/admin/*` read-only endpoints: `Authorization: Bearer <JW_ADMIN_TOKEN>`
//!   (falls back to `JW_ENROLL_ADMIN_TOKEN`). With no admin token configured
//!   these endpoints are disabled (403).
//! - `/node/connect`: when `JW_NODE_IDENTITY_HEADER` is set (e.g. `X-Node-CN`,
//!   filled in by HAProxy from the verified mTLS client certificate), the
//!   header is required and a node may only register under that identity.
//!
//! Secrets are compared as SHA-256 digests in constant time.

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::state::AppState;

type Digest32 = [u8; 32];

#[derive(Clone, Default)]
pub struct AuthConfig {
    api_keys: Vec<Digest32>,
    admin_token: Option<Digest32>,
    /// Header carrying the node identity verified by the TLS terminator.
    pub node_identity_header: Option<HeaderName>,
}

impl AuthConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let mut keys: Vec<String> = std::env::var("JW_API_KEYS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if let Ok(path) = std::env::var("JW_API_KEYS_FILE") {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("cannot read JW_API_KEYS_FILE {path}: {e}"))?;
            keys.extend(parse_key_file(&text));
        }

        let admin = std::env::var("JW_ADMIN_TOKEN")
            .ok()
            .or_else(|| std::env::var("JW_ENROLL_ADMIN_TOKEN").ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        let node_identity_header = match std::env::var("JW_NODE_IDENTITY_HEADER") {
            Ok(v) if !v.trim().is_empty() => Some(
                HeaderName::try_from(v.trim())
                    .map_err(|e| anyhow::anyhow!("invalid JW_NODE_IDENTITY_HEADER: {e}"))?,
            ),
            _ => None,
        };

        Ok(Self::new(&keys, admin.as_deref(), node_identity_header))
    }

    pub fn new(
        api_keys: &[String],
        admin_token: Option<&str>,
        node_identity_header: Option<HeaderName>,
    ) -> Self {
        Self {
            api_keys: api_keys.iter().map(|k| digest(k)).collect(),
            admin_token: admin_token.map(digest),
            node_identity_header,
        }
    }

    pub fn api_open(&self) -> bool {
        self.api_keys.is_empty()
    }

    pub fn admin_enabled(&self) -> bool {
        self.admin_token.is_some()
    }

    pub fn api_key_count(&self) -> usize {
        self.api_keys.len()
    }

    fn check_api_key(&self, headers: &HeaderMap) -> bool {
        if self.api_open() {
            return true;
        }
        let Some(presented) = bearer(headers) else {
            return false;
        };
        let d = digest(presented);
        // Check every key so timing does not reveal which one matched.
        self.api_keys.iter().fold(false, |ok, k| ct_eq(k, &d) | ok)
    }

    pub fn check_admin(&self, headers: &HeaderMap) -> bool {
        match (&self.admin_token, bearer(headers)) {
            (Some(expected), Some(presented)) => ct_eq(expected, &digest(presented)),
            _ => false,
        }
    }

    /// The node identity asserted by the TLS terminator, when required.
    ///
    /// `Ok(None)`: identity binding is not configured. `Err(())`: it is
    /// configured but the header is missing or unusable.
    pub fn node_identity(&self, headers: &HeaderMap) -> Result<Option<String>, ()> {
        let Some(name) = &self.node_identity_header else {
            return Ok(None);
        };
        let v = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
            .ok_or(())?;
        Ok(Some(v))
    }
}

/// One key per line; blank lines and `#` comments are ignored.
fn parse_key_file(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn digest(s: &str) -> Digest32 {
    Sha256::digest(s.as_bytes()).into()
}

fn ct_eq(a: &Digest32, b: &Digest32) -> bool {
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Extract a bearer token from the `Authorization` header.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

fn openai_error(status: StatusCode, message: &str, code: &str) -> Response {
    (
        status,
        Json(json!({ "error": { "message": message, "type": "invalid_request_error", "code": code } })),
    )
        .into_response()
}

/// Middleware for the OpenAI-compatible API.
pub async fn require_api_key(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if state.auth.check_api_key(req.headers()) {
        next.run(req).await
    } else {
        openai_error(
            StatusCode::UNAUTHORIZED,
            "missing or invalid API key",
            "invalid_api_key",
        )
    }
}

/// Middleware for the read-only admin API.
pub async fn require_admin(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if !state.auth.admin_enabled() {
        return openai_error(
            StatusCode::FORBIDDEN,
            "admin API disabled: set JW_ADMIN_TOKEN",
            "admin_disabled",
        );
    }
    if state.auth.check_admin(req.headers()) {
        next.run(req).await
    } else {
        warn!("rejected admin request to {}", req.uri().path());
        openai_error(StatusCode::UNAUTHORIZED, "unauthorized", "unauthorized")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(auth: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(auth).unwrap());
        h
    }

    #[test]
    fn open_api_when_no_keys() {
        let a = AuthConfig::new(&[], None, None);
        assert!(a.api_open());
        assert!(a.check_api_key(&HeaderMap::new()));
    }

    #[test]
    fn api_key_must_match_one_of_the_keys() {
        let a = AuthConfig::new(&["k1".into(), "k2".into()], None, None);
        assert!(a.check_api_key(&headers("Bearer k1")));
        assert!(a.check_api_key(&headers("bearer  k2 ")));
        assert!(!a.check_api_key(&headers("Bearer k3")));
        assert!(!a.check_api_key(&headers("Basic k1")));
        assert!(!a.check_api_key(&headers("Bearer")));
        assert!(!a.check_api_key(&HeaderMap::new()));
    }

    #[test]
    fn admin_disabled_without_token() {
        let a = AuthConfig::new(&[], None, None);
        assert!(!a.admin_enabled());
        assert!(!a.check_admin(&headers("Bearer anything")));
    }

    #[test]
    fn admin_token_checked() {
        let a = AuthConfig::new(&["client".into()], Some("admin"), None);
        assert!(a.check_admin(&headers("Bearer admin")));
        assert!(!a.check_admin(&headers("Bearer client")));
    }

    #[test]
    fn key_file_ignores_comments_and_blanks() {
        assert_eq!(
            parse_key_file("# team keys\nabc\n\n  def  # laptop\n#ghi\n"),
            vec!["abc", "def"]
        );
    }

    #[test]
    fn node_identity_header() {
        let off = AuthConfig::new(&[], None, None);
        assert_eq!(off.node_identity(&HeaderMap::new()), Ok(None));

        let on = AuthConfig::new(&[], None, Some(HeaderName::from_static("x-node-cn")));
        assert_eq!(on.node_identity(&HeaderMap::new()), Err(()));
        let mut h = HeaderMap::new();
        h.insert("x-node-cn", HeaderValue::from_static("\"node-1\""));
        assert_eq!(on.node_identity(&h), Ok(Some("node-1".into())));
        h.insert("x-node-cn", HeaderValue::from_static(""));
        assert_eq!(on.node_identity(&h), Err(()));
    }
}
