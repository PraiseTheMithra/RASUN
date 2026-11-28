//! Address-usage indexer support.
//!
//! RASUN only needs one blockchain-side question answered: "has this
//! address been used yet?" Instead of hardcoding one public explorer, this
//! module lets operators choose an indexer API shape and API root. That
//! makes privacy-preserving deployments with self-hosted infrastructure
//! possible while still keeping sensible public defaults for Bitcoin and
//! Signet.

use serde_json::Value;

use crate::AddressNetwork;
use crate::AppResult;

/// Safe to log: deliberately retains no URL, response body, or underlying error.
/// Removing only reqwest's top-level URL would leave its source chain unchecked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IndexerHttpError {
    Timeout,
    Connection,
    HttpStatus(u16),
    InvalidResponse,
    ResponseBody,
    Request,
}

impl From<reqwest::Error> for IndexerHttpError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else if let Some(status) = error.status() {
            Self::HttpStatus(status.as_u16())
        } else if error.is_connect() {
            Self::Connection
        } else if error.is_decode() {
            Self::InvalidResponse
        } else if error.is_body() {
            Self::ResponseBody
        } else {
            Self::Request
        }
    }
}

impl std::fmt::Display for IndexerHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => f.write_str("address indexer request timed out"),
            Self::Connection => f.write_str("unable to connect to address indexer"),
            Self::HttpStatus(status) => write!(f, "address indexer returned HTTP {status}"),
            Self::InvalidResponse => f.write_str("address indexer returned an invalid response"),
            Self::ResponseBody => f.write_str("unable to read address indexer response"),
            Self::Request => f.write_str("address indexer request failed; check configuration"),
        }
    }
}

impl std::error::Error for IndexerHttpError {}

async fn read_indexer_response(response: reqwest::Response) -> Result<Value, IndexerHttpError> {
    let mut response = response
        .error_for_status()
        .map_err(IndexerHttpError::from)?;
    if response.status().is_redirection() {
        return Err(IndexerHttpError::HttpStatus(response.status().as_u16()));
    }
    const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(IndexerHttpError::from)? {
        if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(body.len()) {
            return Err(IndexerHttpError::InvalidResponse);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| IndexerHttpError::InvalidResponse)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressIndexerKind {
    EsploraAddress,
    EsploraAddressTxs,
}

impl AddressIndexerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EsploraAddress => "esplora-address",
            Self::EsploraAddressTxs => "esplora-address-txs",
        }
    }
}

impl std::fmt::Display for AddressIndexerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddressIndexerConfig {
    kind: AddressIndexerKind,
    base_url: String,
}

impl AddressIndexerConfig {
    pub fn new(network: AddressNetwork, kind: AddressIndexerKind, base_url: Option<&str>) -> Self {
        let base_url = base_url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(normalize_base_url)
            .unwrap_or_else(|| Self::default_base_url(network).to_string());

        Self { kind, base_url }
    }

    pub fn kind(&self) -> AddressIndexerKind {
        self.kind
    }

    pub fn validate(&self) -> AppResult<()> {
        let url = reqwest::Url::parse(&self.base_url)
            .map_err(|_| std::io::Error::other("invalid indexer base URL"))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(std::io::Error::other(
                "indexer base URL must be HTTP(S), without query or fragment",
            )
            .into());
        }
        Ok(())
    }

    pub fn base_url(&self) -> &str {
        self.base_url.as_str()
    }

    pub fn default_base_url(network: AddressNetwork) -> &'static str {
        match network {
            AddressNetwork::Bitcoin => "https://mempool.space/api",
            AddressNetwork::Signet => "https://mempool.space/signet/api",
        }
    }

    pub fn address_usage_url(&self, address: &str) -> String {
        match self.kind {
            AddressIndexerKind::EsploraAddress => {
                format!("{}/address/{address}", self.base_url)
            }
            AddressIndexerKind::EsploraAddressTxs => {
                format!("{}/address/{address}/txs", self.base_url)
            }
        }
    }

    pub async fn is_address_unused(
        &self,
        client: &reqwest::Client,
        address: &str,
    ) -> AppResult<bool> {
        let response = client
            .get(self.address_usage_url(address))
            .send()
            .await
            .map_err(IndexerHttpError::from)?;
        let json = read_indexer_response(response).await?;
        self.parse_address_usage_response(json)
    }

    pub fn parse_address_usage_response(&self, response: Value) -> AppResult<bool> {
        match self.kind {
            AddressIndexerKind::EsploraAddress => parse_esplora_address_response(response),
            AddressIndexerKind::EsploraAddressTxs => parse_esplora_txs_response(response),
        }
    }
}

fn normalize_base_url(value: &str) -> String {
    value.trim_end_matches('/').to_string()
}

fn parse_esplora_address_response(response: Value) -> AppResult<bool> {
    let Some(chain_stats) = response.get("chain_stats") else {
        return Err(std::io::Error::other("indexer response is missing chain_stats").into());
    };
    let Some(mempool_stats) = response.get("mempool_stats") else {
        return Err(std::io::Error::other("indexer response is missing mempool_stats").into());
    };

    let chain_count = tx_count_from_stats(chain_stats)?;
    let mempool_count = tx_count_from_stats(mempool_stats)?;
    Ok(chain_count == 0 && mempool_count == 0)
}

fn parse_esplora_txs_response(response: Value) -> AppResult<bool> {
    let Some(txs) = response.as_array() else {
        return Err(std::io::Error::other("indexer tx response is not a JSON array").into());
    };

    Ok(txs.is_empty())
}

fn tx_count_from_stats(stats: &Value) -> AppResult<u64> {
    stats
        .get("tx_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| std::io::Error::other("indexer stats are missing tx_count").into())
}

#[cfg(test)]
mod tests {
    use super::{AddressIndexerConfig, AddressIndexerKind};
    use crate::AddressNetwork;
    use serde_json::json;

    #[test]
    fn defaults_match_network() {
        assert_eq!(
            AddressIndexerConfig::default_base_url(AddressNetwork::Bitcoin),
            "https://mempool.space/api"
        );
        assert_eq!(
            AddressIndexerConfig::default_base_url(AddressNetwork::Signet),
            "https://mempool.space/signet/api"
        );
    }

    #[test]
    fn trims_trailing_slash_from_custom_base_url() {
        let config = AddressIndexerConfig::new(
            AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            Some("https://indexer.example/api/"),
        );

        assert_eq!(config.base_url(), "https://indexer.example/api");
        assert_eq!(
            config.address_usage_url("tb1qexample"),
            "https://indexer.example/api/address/tb1qexample"
        );
    }

    #[test]
    fn esplora_address_response_marks_unused_address() {
        let config = AddressIndexerConfig::new(
            AddressNetwork::Bitcoin,
            AddressIndexerKind::EsploraAddress,
            None,
        );

        let unused = config
            .parse_address_usage_response(json!({
                "chain_stats": { "tx_count": 0 },
                "mempool_stats": { "tx_count": 0 }
            }))
            .unwrap();

        assert!(unused);
    }

    #[test]
    fn esplora_address_response_marks_seen_address_used() {
        let config = AddressIndexerConfig::new(
            AddressNetwork::Bitcoin,
            AddressIndexerKind::EsploraAddress,
            None,
        );

        let unused = config
            .parse_address_usage_response(json!({
                "chain_stats": { "tx_count": 1 },
                "mempool_stats": { "tx_count": 0 }
            }))
            .unwrap();

        assert!(!unused);
    }

    #[test]
    fn esplora_txs_response_treats_non_empty_list_as_used() {
        let config = AddressIndexerConfig::new(
            AddressNetwork::Bitcoin,
            AddressIndexerKind::EsploraAddressTxs,
            None,
        );

        let unused = config
            .parse_address_usage_response(json!([{ "txid": "abc" }]))
            .unwrap();

        assert!(!unused);
    }

    #[tokio::test]
    async fn indexer_errors_do_not_expose_urls_credentials_or_addresses() {
        use super::{IndexerHttpError, read_indexer_response};
        use reqwest::ResponseBuilderExt;
        const URL: &str = "https://PRIVATE_USER:PRIVATE_PASSWORD@indexer.example/api/address/PRIVATE_ADDRESS?token=PRIVATE_TOKEN";
        for (status, body) in [
            (200, "not JSON PRIVATE_BODY"),
            (503, "PRIVATE_BODY"),
            (302, "PRIVATE_BODY"),
        ] {
            let response = http::Response::builder()
                .status(status)
                .url(reqwest::Url::parse(URL).unwrap())
                .body(body)
                .unwrap();
            let error = read_indexer_response(response.into()).await.unwrap_err();
            let output = crate::test_support::CapturedLog::default();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer({
                    let output = output.clone();
                    move || output.clone()
                })
                .finish();
            tracing::subscriber::with_default(
                subscriber,
                || tracing::error!(?error, %error, "indexer lookup failed"),
            );
            let rendered = output.contents();
            assert!(rendered.contains("indexer lookup failed"));
            for secret in [
                "PRIVATE_USER",
                "PRIVATE_PASSWORD",
                "PRIVATE_ADDRESS",
                "PRIVATE_TOKEN",
                "PRIVATE_BODY",
                "indexer.example",
            ] {
                assert!(!rendered.contains(secret), "leaked {secret}");
            }
            assert!(std::error::Error::source(&error).is_none());
            assert_eq!(
                error,
                if status == 200 {
                    IndexerHttpError::InvalidResponse
                } else {
                    IndexerHttpError::HttpStatus(status)
                }
            );
        }
        let error = reqwest::Client::new()
            .get("http://[PRIVATE_ADDRESS")
            .build()
            .unwrap_err();
        let error = IndexerHttpError::from(error);
        assert!(!format!("{error:?} {error}").contains("PRIVATE_ADDRESS"));
    }

    #[test]
    fn extreme_transaction_counts_are_used_without_overflow() {
        let config = AddressIndexerConfig::new(
            AddressNetwork::Signet,
            AddressIndexerKind::EsploraAddress,
            None,
        );
        assert!(
            !config
                .parse_address_usage_response(
                    json!({"chain_stats":{"tx_count":u64::MAX},"mempool_stats":{"tx_count":1}})
                )
                .unwrap()
        );
    }

    #[tokio::test]
    async fn oversized_response_is_rejected() {
        let response = http::Response::new(" ".repeat(2 * 1024 * 1024 + 1));
        assert!(super::read_indexer_response(response.into()).await.is_err());
    }

    #[tokio::test]
    async fn interrupted_body_error_drops_request_url_and_source() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, wait_for_headers) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let received = socket.read(&mut buffer).unwrap();
                assert!(received > 0);
                request.extend_from_slice(&buffer[..received]);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nPRIVATE_BODY").unwrap();
            // Close only after reqwest has handed the headers to the caller.
            wait_for_headers
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        });
        let client = crate::wallet::build_indexer_http_client(None).unwrap();
        let response = client
            .get(format!(
                "http://{address}/address/PRIVATE_ADDRESS?token=PRIVATE_TOKEN"
            ))
            .send()
            .await
            .unwrap();
        release.send(()).unwrap();
        let error = super::read_indexer_response(response).await.unwrap_err();
        worker.join().unwrap();
        assert!(std::error::Error::source(&error).is_none());
        let rendered = format!("{error:?} {error}");
        for secret in [
            "PRIVATE_ADDRESS",
            "PRIVATE_TOKEN",
            "PRIVATE_BODY",
            "127.0.0.1",
        ] {
            assert!(!rendered.contains(secret));
        }
    }
}
