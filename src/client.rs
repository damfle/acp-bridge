//! HTTP client construction and bridge state assembly from a config URL.

use crate::bridge::BridgeState;
use crate::error::Result;
use crate::server::HealthState;
use crate::sse::normalize_endpoint;
use crate::tls::TlsConfig;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Create the HTTP client with a connect timeout and the given TLS settings
///
/// # Errors
///
/// Returns an error if the TLS configuration is invalid, a certificate file
/// cannot be read or parsed, or the client cannot be built (TLS backend
/// failure).
///
/// # Examples
///
/// ```
/// use acp_bridge::client::create_http_client;
/// use acp_bridge::tls::TlsConfig;
///
/// let client = create_http_client(&TlsConfig::default()).unwrap();
/// drop(client);
/// ```
pub fn create_http_client(tls: &TlsConfig) -> Result<reqwest::Client> {
    let builder = reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(10));
    Ok(tls.apply(builder)?.build()?)
}

/// Build the bridge state from a config URL and TLS settings
///
/// # Errors
///
/// Returns an error if the HTTP client cannot be built (TLS configuration or
/// backend failure).
///
/// # Examples
///
/// ```
/// use acp_bridge::client::build_state;
/// use acp_bridge::server::HealthState;
/// use acp_bridge::tls::TlsConfig;
/// use tokio::sync::mpsc;
///
/// let (tx, _rx) = mpsc::unbounded_channel();
/// let state = build_state("http://127.0.0.1:3000/", &TlsConfig::default(), tx, HealthState::new()).unwrap();
/// assert_eq!(state.endpoint, "http://127.0.0.1:3000/acp");
/// ```
pub fn build_state(
    url: &str,
    tls: &TlsConfig,
    stdout_tx: mpsc::UnboundedSender<String>,
    health: HealthState,
) -> Result<Arc<BridgeState>> {
    let http = create_http_client(tls)?;
    let endpoint = normalize_endpoint(url);
    Ok(Arc::new(BridgeState::new(
        http, endpoint, stdout_tx, health,
    )))
}
