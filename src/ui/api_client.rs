//! HTTP client the UI service (`SERVICE_MODE=ui`) uses to reach the API
//! service for everything it can't do itself (it has no `db`/`semantic`):
//! fetching page data for the search UI and forwarding link-check pings.
//!
//! Deliberately offers no way to disable certificate verification - the
//! only TLS knob exposed is an *additional* trusted root
//! (`API_CA_CERT_PATH`), for talking to the API service's self-signed dev
//! cert (see `config::TlsMode::SelfSigned`) without weakening verification
//! for every other connection this client might make.

use std::time::Duration;

use crate::config::ApiClientConfig;
use crate::ui::pages::{UiPageData, UiQuery};

/// Request timeout for every call this client makes - generous enough for
/// a search (which itself may involve an LLM-backed near-duplicate check or
/// a Qdrant round-trip on the API side) without leaving a UI-service
/// request hanging indefinitely if the API service is unreachable.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct ApiClient {
    client: reqwest::Client,
    /// `API_BASE_URL` with any trailing slash already stripped (see
    /// `config::AppConfig::load`) - every path joined onto this starts with
    /// its own leading `/`.
    base_url: String,
    /// `SERVICE_API_KEY`, sent as a bearer token on every request when set
    /// - see `api::middleware::require_api_auth`'s matching bypass on the
    /// API side.
    service_api_key: Option<String>,
}

impl ApiClient {
    /// Build the client from config. Fails only if `API_CA_CERT_PATH` is
    /// set but unreadable/not valid PEM, or if the underlying
    /// `reqwest::Client` itself can't be constructed - both effectively
    /// startup-time configuration errors, not something to discover on the
    /// first search request.
    pub fn new(config: &ApiClientConfig, service_api_key: Option<String>) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder().timeout(REQUEST_TIMEOUT);

        if let Some(path) = &config.ca_cert_path {
            let pem = std::fs::read(path)
                .map_err(|e| format!("Failed to read API_CA_CERT_PATH '{}': {}", path, e))?;
            let cert = reqwest::Certificate::from_pem(&pem)
                .map_err(|e| format!("API_CA_CERT_PATH '{}' is not a valid PEM certificate: {}", path, e))?;
            builder = builder.add_root_certificate(cert);
        }

        let client = builder
            .build()
            .map_err(|e| format!("Failed to build API HTTP client: {}", e))?;

        Ok(Self {
            client,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            service_api_key,
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}{}", self.base_url, path);
        let request = self.client.request(method, url);
        match &self.service_api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }

    /// `GET /api/ui/page-data` on the API service, forwarding `params`
    /// as-is (see `UiQuery`'s `Serialize` impl) and deserializing the JSON
    /// body straight back into the same `UiPageData` the API side built it
    /// from. Every failure mode - connection refused, TLS handshake
    /// failure, timeout, a non-2xx status, or a response that isn't valid
    /// `UiPageData` JSON - collapses to a single `Err(String)`; the caller
    /// (`ui_handler`) doesn't need to distinguish them, only log the detail
    /// and show a generic "unavailable" message.
    pub async fn fetch_page_data(&self, params: &UiQuery) -> Result<UiPageData, String> {
        let response = self
            .request(reqwest::Method::GET, "/api/ui/page-data")
            .query(params)
            .send()
            .await
            .map_err(|e| format!("request to API backend failed: {}", e))?;

        let status = response.status();
        if !status.is_success() {
            return Err(format!("API backend returned unexpected status {}", status));
        }

        response
            .json::<UiPageData>()
            .await
            .map_err(|e| format!("API backend response was not valid page data: {}", e))
    }

    /// Fire-and-forget forward of a link-check ping to
    /// `POST /api/link-check` on the API service - see
    /// `pages::link_check_forward_handler`, which always responds `204`
    /// regardless of what this does. A failure here is only ever logged
    /// (`warn`), since the caller already got its `204` and there's no
    /// meaningful retry for a single sendBeacon ping.
    pub async fn forward_link_check(&self, url: &str) {
        let result = self
            .request(reqwest::Method::POST, "/api/link-check")
            .query(&[("url", url)])
            .send()
            .await;

        if let Err(e) = result {
            tracing::warn!("Failed to forward link-check for {}: {}", url, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_trailing_slash_is_stripped() {
        let config = ApiClientConfig {
            base_url: "https://api.example.com/".to_string(),
            ca_cert_path: None,
        };
        let client = ApiClient::new(&config, None).unwrap();
        assert_eq!(client.base_url, "https://api.example.com");
    }

    #[test]
    fn missing_ca_cert_file_is_a_clear_error_not_a_panic() {
        let config = ApiClientConfig {
            base_url: "https://api.example.com".to_string(),
            ca_cert_path: Some("/nonexistent/path/to/cert.pem".to_string()),
        };
        let err = ApiClient::new(&config, None).unwrap_err();
        assert!(err.contains("API_CA_CERT_PATH"), "unexpected error: {}", err);
    }

    #[test]
    fn invalid_pem_contents_is_a_clear_error_not_a_panic() {
        let dir = std::env::temp_dir().join(format!("clairity-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("not-a-cert.pem");
        std::fs::write(&path, b"this is not a PEM certificate").unwrap();

        let config = ApiClientConfig {
            base_url: "https://api.example.com".to_string(),
            ca_cert_path: Some(path.to_str().unwrap().to_string()),
        };
        let err = ApiClient::new(&config, None).unwrap_err();
        assert!(err.contains("not a valid PEM"), "unexpected error: {}", err);

        std::fs::remove_file(&path).ok();
    }
}
